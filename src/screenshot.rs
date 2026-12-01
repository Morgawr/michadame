//! Fullscreen screenshot (`S`) and realistic smartphone monitor photo (`Ctrl+S`) capture
//! and RAM-backed clipboard publishing.

use crate::devices::filter_type::CrtFilter;
use crate::replay::clipboard::Clipboard;
use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use image::{codecs::jpeg::JpegEncoder, ColorType, RgbaImage};
use rand::Rng;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};

/// If the video paint callback hasn't picked up a screenshot request within this timeout,
/// the pending request is cleared so it cannot get stuck.
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(1500);

/// JPEG quality for normal (`S`) screenshots: crisp visual quality with compact file size.
const NORMAL_SCREENSHOT_JPEG_QUALITY: u8 = 88;

/// Pre-normalized 7-tap tent blur weights for the ambient/bloom mipmap.
const AMBIENT_TENT_WEIGHTS: [f32; 7] = [
    1.0 / 16.0,
    2.0 / 16.0,
    3.0 / 16.0,
    4.0 / 16.0,
    3.0 / 16.0,
    2.0 / 16.0,
    1.0 / 16.0,
];

/// Dual-scale ABS grain tiling scales for the CRT bezel.
const CRT_GRAIN_SCALES: GrainTileScales = GrainTileScales {
    primary: 2.1,
    diag_a: 1.45,
    diag_b: 0.95,
};

/// Dual-scale ABS grain tiling scales for the flat LCD bezel.
const LCD_GRAIN_SCALES: GrainTileScales = GrainTileScales {
    primary: 2.8,
    diag_a: 1.9,
    diag_b: 1.2,
};

/// Bezel overhang shadow profile for curved/flat CRT glass.
const CRT_OVERHANG_SHADOW: OverhangShadowSpec = OverhangShadowSpec {
    width: 0.024,
    base_bias: 0.65,
    dir_weight: 0.35,
    power: 1.6,
    strength: 0.58,
};

/// Bezel overhang shadow profile for recessed flat LCD panels.
const LCD_OVERHANG_SHADOW: OverhangShadowSpec = OverhangShadowSpec {
    width: 0.011,
    base_bias: 0.60,
    dir_weight: 0.40,
    power: 1.7,
    strength: 0.46,
};

/// Pixel dimensions of an image or grid buffer (`width x height`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDims {
    pub width: u32,
    pub height: u32,
}

/// Normalized 2D monitor/texture UV coordinate where `[0.0, 1.0]^2` is the active screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Uv {
    pub u: f32,
    pub v: f32,
}

/// Normalized smartphone camera sensor coordinate in `[-1.0, 1.0]^2`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SensorCoord {
    pub nx: f32,
    pub ny: f32,
}

/// Screenshot capture mode triggered by keyboard hotkeys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotMode {
    /// Normal clean fullscreen screenshot (`S`).
    Normal,
    /// Realistic low-quality smartphone photo of the monitor (`Ctrl+S`).
    PhonePhoto,
}

/// Snapshot of the active display, shader, and room lighting state at the moment a screenshot
/// is requested. Used by [`ScreenshotMode::PhonePhoto`] to synthesize the physical monitor,
/// bezel/toolbar, glass reflections, and room lighting.
#[derive(Clone, Debug)]
pub struct PhotoSceneContext {
    pub crt_filter: CrtFilter,
    pub dark_room: bool,
    pub retro_pc_frame_already_drawn: bool,
    pub crt_glass_already_drawn: bool,
    pub is_fullscreen: bool,
    pub window_title: String,
    pub warp: [f32; 2],
    pub corner_size: f32,
    pub border_crop: [f32; 4],
    pub halo: crate::app::models::HaloSettings,
    pub beam: crate::app::models::BeamSettings,
}

impl Default for PhotoSceneContext {
    fn default() -> Self {
        Self {
            crt_filter: CrtFilter::Off,
            dark_room: false,
            retro_pc_frame_already_drawn: false,
            crt_glass_already_drawn: false,
            is_fullscreen: false,
            window_title: "Michadame".to_string(),
            warp: [0.031, 0.041],
            corner_size: 0.0,
            border_crop: [0.0; 4],
            halo: crate::app::models::HaloSettings::default(),
            beam: crate::app::models::BeamSettings::default(),
        }
    }
}

/// Pending screenshot capture request waiting for the next video frame render.
#[derive(Clone, Debug)]
pub struct ScreenshotRequest {
    pub mode: ScreenshotMode,
    pub scene: PhotoSceneContext,
    pub requested_at: Instant,
}

/// Result of a background screenshot encode + clipboard publish task.
#[derive(Clone, Debug)]
pub enum ScreenshotEvent {
    Copied(ScreenshotMode),
    Failed(ScreenshotMode, String),
}

/// Manages pending screenshot requests and background clipboard worker notifications.
pub struct ScreenshotState {
    pending: Arc<Mutex<Option<ScreenshotRequest>>>,
    in_flight: Arc<AtomicBool>,
    tx: Sender<ScreenshotEvent>,
    rx: Receiver<ScreenshotEvent>,
}

impl Default for ScreenshotState {
    fn default() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self {
            pending: Arc::new(Mutex::new(None)),
            in_flight: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
        }
    }
}

impl ScreenshotState {
    /// Queues a screenshot capture for the next rendered video frame.
    /// Returns `false` if a screenshot capture or clipboard copy is already in progress.
    pub fn request(&mut self, mode: ScreenshotMode, scene: PhotoSceneContext) -> bool {
        if self.in_flight.load(Ordering::Acquire) {
            return false;
        }
        let Ok(mut guard) = self.pending.lock() else {
            return false;
        };
        if guard.is_some() {
            return false;
        }
        *guard = Some(ScreenshotRequest {
            mode,
            scene,
            requested_at: Instant::now(),
        });
        true
    }

    /// Returns `true` if a screenshot request is waiting to be captured on the current frame.
    pub fn has_pending(&self) -> bool {
        self.pending.lock().map(|p| p.is_some()).unwrap_or(false)
    }

    /// Returns the mode of the currently pending screenshot request, if any.
    pub fn pending_mode(&self) -> Option<ScreenshotMode> {
        self.pending
            .lock()
            .ok()
            .and_then(|p| p.as_ref().map(|r| r.mode))
    }

    /// Returns a cloneable handle for the GPU paint callback in `draw_video_player`.
    pub fn capture_handle(&self) -> ScreenshotCaptureHandle {
        ScreenshotCaptureHandle {
            pending: self.pending.clone(),
            in_flight: self.in_flight.clone(),
            tx: self.tx.clone(),
        }
    }

    /// Polls completed screenshot events and expires timed-out pending requests.
    pub fn poll_events(&mut self) -> Vec<ScreenshotEvent> {
        self.expire_timed_out_pending();
        std::iter::from_fn(|| self.rx.try_recv().ok()).collect()
    }

    fn expire_timed_out_pending(&self) {
        let Ok(mut guard) = self.pending.lock() else {
            return;
        };
        let Some(req) = guard.as_ref() else {
            return;
        };
        if req.requested_at.elapsed() > CAPTURE_TIMEOUT {
            let mode = req.mode;
            *guard = None;
            let _ = self.tx.send(ScreenshotEvent::Failed(
                mode,
                "Timed out waiting for video frame".to_string(),
            ));
        }
    }
}

/// Owned RGBA frame captured from the GPU framebuffer.
struct CapturedFrame {
    pixels: Vec<u8>,
    dims: ImageDims,
}

/// Background worker payload for encoding and publishing a captured screenshot.
struct ClipboardWorkerJob {
    request: ScreenshotRequest,
    frame: CapturedFrame,
    clipboard: Arc<Clipboard>,
    in_flight: Arc<AtomicBool>,
    tx: Sender<ScreenshotEvent>,
    ctx: egui::Context,
}

/// Cloneable handle passed into the video player's post-background `PaintCallback`.
#[derive(Clone)]
pub struct ScreenshotCaptureHandle {
    pending: Arc<Mutex<Option<ScreenshotRequest>>>,
    in_flight: Arc<AtomicBool>,
    tx: Sender<ScreenshotEvent>,
}

impl ScreenshotCaptureHandle {
    pub fn has_pending(&self) -> bool {
        self.pending.lock().map(|p| p.is_some()).unwrap_or(false)
    }

    pub fn pending_mode(&self) -> Option<ScreenshotMode> {
        self.pending
            .lock()
            .ok()
            .and_then(|p| p.as_ref().map(|r| r.mode))
    }

    pub fn take_pending(&self) -> Option<ScreenshotRequest> {
        self.pending.lock().ok()?.take()
    }

    /// Processes the captured RGBA frame on a background thread and publishes the encoded
    /// image directly to the RAM-backed system clipboard.
    pub fn save_to_clipboard(
        &self,
        request: ScreenshotRequest,
        shot: Option<(Vec<u8>, u32, u32)>,
        clipboard: Arc<Clipboard>,
        ctx: egui::Context,
    ) {
        let Some((pixels, width, height)) = shot else {
            self.fail_and_repaint(
                request.mode,
                "Failed to read framebuffer pixels".to_string(),
                &ctx,
            );
            return;
        };

        let mode = request.mode;
        self.in_flight.store(true, Ordering::Release);
        let job = ClipboardWorkerJob {
            request,
            frame: CapturedFrame {
                pixels,
                dims: ImageDims { width, height },
            },
            clipboard,
            in_flight: self.in_flight.clone(),
            tx: self.tx.clone(),
            ctx: ctx.clone(),
        };
        self.spawn_clipboard_worker(mode, job, &ctx);
    }

    fn spawn_clipboard_worker(
        &self,
        mode: ScreenshotMode,
        job: ClipboardWorkerJob,
        ctx: &egui::Context,
    ) {
        let spawned = std::thread::Builder::new()
            .name("screenshot-clipboard-copy".into())
            .spawn(move || run_clipboard_worker(job));
        if let Err(e) = spawned {
            self.in_flight.store(false, Ordering::Release);
            self.fail_and_repaint(mode, format!("Failed to spawn screenshot worker: {e}"), ctx);
        }
    }

    fn fail_and_repaint(&self, mode: ScreenshotMode, message: String, ctx: &egui::Context) {
        let _ = self.tx.send(ScreenshotEvent::Failed(mode, message));
        ctx.request_repaint();
    }
}

fn encode_and_publish_frame(
    request: &ScreenshotRequest,
    frame: &CapturedFrame,
    clipboard: &Arc<Clipboard>,
) -> anyhow::Result<()> {
    match request.mode {
        ScreenshotMode::Normal => encode_normal_jpeg(&frame.pixels, frame.dims)
            .and_then(|bytes| {
                clipboard.publish_bytes(
                    &crate::replay::clipboard::FileTemplate {
                        prefix: "screenshot-".into(),
                        suffix: ".jpg".into(),
                    },
                    &bytes,
                )
            })
            .map(|_| ()),
        ScreenshotMode::PhonePhoto => {
            let mut rng = rand::thread_rng();
            let params = PhotoCameraParams::random(&mut rng, &request.scene);
            encode_phone_photo_jpeg(&frame.pixels, frame.dims, &request.scene, &params)
                .and_then(|bytes| {
                    clipboard.publish_bytes(
                        &crate::replay::clipboard::FileTemplate {
                            prefix: "IMG_".into(),
                            suffix: ".jpg".into(),
                        },
                        &bytes,
                    )
                })
                .map(|_| ())
        }
    }
}

fn run_clipboard_worker(job: ClipboardWorkerJob) {
    let mode = job.request.mode;
    let result = encode_and_publish_frame(&job.request, &job.frame, &job.clipboard);
    job.in_flight.store(false, Ordering::Release);
    match result {
        Ok(()) => {
            let _ = job.tx.send(ScreenshotEvent::Copied(mode));
        }
        Err(e) => {
            let _ = job.tx.send(ScreenshotEvent::Failed(mode, e.to_string()));
        }
    }
    job.ctx.request_repaint();
    job.ctx.request_repaint_of(egui::ViewportId::ROOT);
}

fn match_screenshot_hotkey(event: &egui::Event) -> Option<ScreenshotMode> {
    match event {
        egui::Event::Key {
            key: egui::Key::S,
            pressed: true,
            repeat: false,
            modifiers,
            ..
        } if (modifiers.ctrl || modifiers.command) && !modifiers.alt && !modifiers.shift => {
            Some(ScreenshotMode::PhonePhoto)
        }
        egui::Event::Key {
            key: egui::Key::S,
            pressed: true,
            repeat: false,
            modifiers,
            ..
        } if modifiers.is_none() => Some(ScreenshotMode::Normal),
        _ => None,
    }
}

/// Checks whether `Ctrl+S` (smartphone photo) or `S` (normal screenshot) was pressed in `ctx`
/// (ignoring active text input) and consumes the key event so other viewports in the same
/// frame do not double-trigger it.
pub fn check_screenshot_hotkeys(ctx: &egui::Context) -> Option<ScreenshotMode> {
    if ctx.wants_keyboard_input() {
        return None;
    }
    ctx.input_mut(|input| {
        let mut found = None;
        input.events.retain(|event| {
            let mode = match_screenshot_hotkey(event);
            if mode.is_some() {
                found = found.or(mode);
            }
            mode.is_none()
        });
        found
    })
}

/// Encodes raw RGBA pixels (top-left origin) into a good-quality JPEG image buffer.
pub fn encode_normal_jpeg(pixels: &[u8], dims: ImageDims) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        dims.width > 0 && dims.height > 0,
        "Invalid screenshot dimensions"
    );
    let num_pixels = (dims.width as usize) * (dims.height as usize);
    anyhow::ensure!(
        pixels.len() == num_pixels * 4,
        "Unexpected RGBA pixel buffer length"
    );
    let mut rgb = vec![0u8; num_pixels * 3];
    for (src, dst) in pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgb.as_chunks_mut::<3>().0.iter_mut())
    {
        *dst = [src[0], src[1], src[2]];
    }
    let mut out = Vec::with_capacity(num_pixels / 2);
    let mut encoder = JpegEncoder::new_with_quality(&mut out, NORMAL_SCREENSHOT_JPEG_QUALITY);
    encoder.encode(&rgb, dims.width, dims.height, ColorType::Rgb8.into())?;
    Ok(out)
}

/// Cached NEC PC-98 CRT bezel texture atlas (`assets/nec_pc98_bezel.png`, top-left origin).
fn bezel_atlas() -> &'static RgbaImage {
    static BEZEL: OnceLock<RgbaImage> = OnceLock::new();
    BEZEL.get_or_init(|| {
        image::load_from_memory(include_bytes!("../assets/nec_pc98_bezel.png"))
            .expect("Failed to load nec_pc98_bezel.png")
            .to_rgba8()
    })
}

/// Cached photographer silhouette reflection mask (`assets/crt_reflection_silhouette.png`, top-left origin).
fn silhouette_mask() -> &'static RgbaImage {
    static SILHOUETTE: OnceLock<RgbaImage> = OnceLock::new();
    SILHOUETTE.get_or_init(|| {
        image::load_from_memory(include_bytes!("../assets/crt_reflection_silhouette.png"))
            .expect("Failed to load crt_reflection_silhouette.png")
            .to_rgba8()
    })
}

/// Randomized camera pose, unsteady hand shake, room reflection, and sensor parameters
/// for synthesizing a realistic smartphone photo of the user's monitor (`Ctrl+S`).
#[derive(Clone, Debug)]
pub struct PhotoCameraParams {
    /// Wrist roll rotation in radians (~1.0° to 4.2° clockwise or counter-clockwise).
    pub roll_rad: f32,
    /// Horizontal perspective keystone yaw angle in radians.
    pub yaw_rad: f32,
    /// Vertical perspective keystone pitch angle in radians.
    pub pitch_rad: f32,
    /// Framing scale (> 1.0 zooms out slightly to show more monitor bezel/surroundings).
    pub zoom: f32,
    /// Off-center horizontal framing shift in normalized monitor units.
    pub pan_x: f32,
    /// Off-center vertical framing shift in normalized monitor units.
    pub pan_y: f32,
    /// Smartphone wide-angle lens barrel distortion coefficient.
    pub barrel_k1: f32,
    /// Unsteady hand motion-blur direction in radians.
    pub shake_angle_rad: f32,
    /// Unsteady hand motion-blur length in output pixels.
    pub shake_px: f32,
    /// Radial lens softness / slight autofocus imperfection.
    pub defocus_strength: f32,
    /// Auto-exposure multiplier.
    pub exposure_gain: f32,
    /// Smartphone auto-white-balance RGB channel multipliers (screens photograph slightly cool/cyan-blue).
    pub wb_rgb: [f32; 3],
    /// Spatial frequency of the sensor-vs-panel moiré interference pattern.
    pub moire_freq: f32,
    /// Orientation angle of the moiré interference pattern.
    pub moire_angle_rad: f32,
    /// Amplitude of the moiré interference pattern.
    pub moire_strength: f32,
    /// Vertical center `[0.0, 1.0]` of the 60Hz CRT rolling-shutter phosphor refresh band.
    pub shutter_band_y: f32,
    /// Strength of the CRT rolling-shutter band.
    pub shutter_band_strength: f32,
    /// Offset of the overhead room light / photographer reflection on the screen glass.
    pub light_offset: [f32; 2],
    /// Whether a subtle smartphone flash / warm room lamp reflection appears on the glass.
    pub flash_active: bool,
    /// Position of the flash / lamp reflection in normalized screen space `[-1.0, 1.0]^2`.
    pub flash_pos: [f32; 2],
    /// Intensity of the flash / lamp reflection.
    pub flash_intensity: f32,
    /// High-ISO luminance grain strength.
    pub iso_noise_lum: f32,
    /// Low-frequency YCbCr chroma blotch noise strength.
    pub iso_noise_chroma: f32,
    /// Smartphone lens corner vignetting strength.
    pub vignette_strength: f32,
    /// Lateral chromatic aberration strength near frame corners.
    pub chromatic_aberration: f32,
    /// JPEG compression quality (lower = more authentic 8x8 DCT block artifacts).
    pub jpeg_quality: u8,
    /// Per-photo deterministic noise seed.
    pub seed: u64,
}

struct CameraPoseSample {
    roll_rad: f32,
    yaw_rad: f32,
    pitch_rad: f32,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    barrel_k1: f32,
}

struct CameraOpticsSample {
    shake_angle_rad: f32,
    shake_px: f32,
    defocus_strength: f32,
    exposure_gain: f32,
    wb_rgb: [f32; 3],
}

struct CameraInterferenceSample {
    moire_freq: f32,
    moire_angle_rad: f32,
    moire_strength: f32,
    shutter_band_y: f32,
    shutter_band_strength: f32,
}

struct CameraReflectionSample {
    light_offset: [f32; 2],
    flash_active: bool,
    flash_pos: [f32; 2],
    flash_intensity: f32,
}

struct CameraSignalSample {
    interference: CameraInterferenceSample,
    reflection: CameraReflectionSample,
}

struct CameraSensorSample {
    iso_noise_lum: f32,
    iso_noise_chroma: f32,
    vignette_strength: f32,
    chromatic_aberration: f32,
    jpeg_quality: u8,
    seed: u64,
}

/// Returns whether the active CRT preset applies non-zero tube curvature warp.
fn scene_has_crt_warp(scene: &PhotoSceneContext) -> bool {
    let non_zero_warp = scene.warp[0] > 0.001 || scene.warp[1] > 0.001;
    match scene.crt_filter {
        CrtFilter::Halo => scene.halo.curvature && non_zero_warp,
        CrtFilter::Beam => scene.beam.curvature && non_zero_warp,
        CrtFilter::Lottes => non_zero_warp,
        CrtFilter::Off => false,
    }
}

fn sample_camera_pose<R: Rng + ?Sized>(rng: &mut R, scene: &PhotoSceneContext) -> CameraPoseSample {
    let is_crt = scene.crt_filter != CrtFilter::Off;
    let roll_deg = rng.gen_range(0.85f32..2.6f32) * if rng.gen_bool(0.5) { 1.0 } else { -1.0 };
    let yaw_deg = rng.gen_range(-4.0f32..4.0f32);
    let pitch_deg = rng.gen_range(-3.4f32..3.4f32);
    let zoom = if is_crt {
        rng.gen_range(1.012f32..1.042f32)
    } else {
        rng.gen_range(1.022f32..1.052f32)
    };
    let pan_angle = rng.gen_range(0.0f32..std::f32::consts::TAU);
    let pan_mag = rng.gen_range(0.018f32..0.032f32);
    let barrel_k1 = if is_crt && scene_has_crt_warp(scene) {
        rng.gen_range(0.002f32..0.007f32)
    } else {
        0.0
    };
    CameraPoseSample {
        roll_rad: roll_deg.to_radians(),
        yaw_rad: yaw_deg.to_radians(),
        pitch_rad: pitch_deg.to_radians(),
        zoom,
        pan_x: (pan_angle.cos() * pan_mag).clamp(-0.028, 0.028),
        pan_y: (pan_angle.sin() * pan_mag).clamp(-0.026, 0.026),
        barrel_k1,
    }
}

fn sample_camera_optics<R: Rng + ?Sized>(rng: &mut R, dark: bool) -> CameraOpticsSample {
    let shake_angle_rad = rng.gen_range(0.0f32..std::f32::consts::TAU);
    let shake_px = if dark {
        rng.gen_range(0.22f32..0.42f32)
    } else {
        rng.gen_range(0.14f32..0.30f32)
    };
    let defocus_strength = rng.gen_range(0.06f32..0.16f32);
    let exposure_gain = if dark {
        rng.gen_range(1.03f32..1.14f32)
    } else {
        rng.gen_range(0.98f32..1.07f32)
    };
    let wb_rgb = [
        rng.gen_range(0.95f32..0.99f32),
        rng.gen_range(0.99f32..1.02f32),
        rng.gen_range(1.03f32..1.09f32),
    ];
    CameraOpticsSample {
        shake_angle_rad,
        shake_px,
        defocus_strength,
        exposure_gain,
        wb_rgb,
    }
}

fn sample_camera_interference<R: Rng + ?Sized>(
    rng: &mut R,
    is_crt: bool,
    roll_rad: f32,
) -> CameraInterferenceSample {
    let moire_freq = if is_crt {
        rng.gen_range(135.0f32..205.0f32)
    } else {
        rng.gen_range(170.0f32..245.0f32)
    };
    let moire_angle_rad = roll_rad + rng.gen_range(-0.14f32..0.14f32);
    let moire_strength = if is_crt {
        rng.gen_range(0.018f32..0.036f32)
    } else {
        rng.gen_range(0.030f32..0.056f32)
    };
    let shutter_band_y = rng.gen_range(0.12f32..0.88f32);
    let shutter_band_strength = if is_crt {
        rng.gen_range(0.05f32..0.11f32)
    } else {
        0.0
    };
    CameraInterferenceSample {
        moire_freq,
        moire_angle_rad,
        moire_strength,
        shutter_band_y,
        shutter_band_strength,
    }
}

fn sample_camera_reflection<R: Rng + ?Sized>(
    rng: &mut R,
    scene: &PhotoSceneContext,
    pose: &CameraPoseSample,
) -> CameraReflectionSample {
    let is_crt = scene.crt_filter != CrtFilter::Off;
    let light_offset = [
        rng.gen_range(-0.14f32..0.14f32) - pose.yaw_rad * 0.8,
        rng.gen_range(-0.10f32..0.10f32) + pose.pitch_rad * 0.8,
    ];
    let flash_active = is_crt && !scene.dark_room && rng.gen_bool(0.38);
    let flash_pos = [
        rng.gen_range(-0.38f32..0.38f32),
        rng.gen_range(-0.35f32..0.25f32),
    ];
    let flash_intensity = if flash_active {
        rng.gen_range(0.16f32..0.36f32)
    } else {
        0.0
    };
    CameraReflectionSample {
        light_offset,
        flash_active,
        flash_pos,
        flash_intensity,
    }
}

fn sample_camera_sensor<R: Rng + ?Sized>(rng: &mut R, dark: bool) -> CameraSensorSample {
    let iso_noise_lum = if dark {
        rng.gen_range(0.014f32..0.024f32)
    } else {
        rng.gen_range(0.006f32..0.013f32)
    };
    let iso_noise_chroma = if dark {
        rng.gen_range(0.009f32..0.017f32)
    } else {
        rng.gen_range(0.004f32..0.009f32)
    };
    let vignette_strength = rng.gen_range(0.10f32..0.19f32);
    let chromatic_aberration = rng.gen_range(0.00035f32..0.00085f32);
    let jpeg_quality = rng.gen_range(80u8..=88u8);
    let seed = rng.gen::<u64>();
    CameraSensorSample {
        iso_noise_lum,
        iso_noise_chroma,
        vignette_strength,
        chromatic_aberration,
        jpeg_quality,
        seed,
    }
}

fn assemble_camera_params(
    pose: CameraPoseSample,
    optics: CameraOpticsSample,
    signal: CameraSignalSample,
    sensor: CameraSensorSample,
) -> PhotoCameraParams {
    PhotoCameraParams {
        roll_rad: pose.roll_rad,
        yaw_rad: pose.yaw_rad,
        pitch_rad: pose.pitch_rad,
        zoom: pose.zoom,
        pan_x: pose.pan_x,
        pan_y: pose.pan_y,
        barrel_k1: pose.barrel_k1,
        shake_angle_rad: optics.shake_angle_rad,
        shake_px: optics.shake_px,
        defocus_strength: optics.defocus_strength,
        exposure_gain: optics.exposure_gain,
        wb_rgb: optics.wb_rgb,
        moire_freq: signal.interference.moire_freq,
        moire_angle_rad: signal.interference.moire_angle_rad,
        moire_strength: signal.interference.moire_strength,
        shutter_band_y: signal.interference.shutter_band_y,
        shutter_band_strength: signal.interference.shutter_band_strength,
        light_offset: signal.reflection.light_offset,
        flash_active: signal.reflection.flash_active,
        flash_pos: signal.reflection.flash_pos,
        flash_intensity: signal.reflection.flash_intensity,
        iso_noise_lum: sensor.iso_noise_lum,
        iso_noise_chroma: sensor.iso_noise_chroma,
        vignette_strength: sensor.vignette_strength,
        chromatic_aberration: sensor.chromatic_aberration,
        jpeg_quality: sensor.jpeg_quality,
        seed: sensor.seed,
    }
}

impl PhotoCameraParams {
    /// Generates a randomized set of smartphone photo parameters tailored to `scene`,
    /// constrained so that the photo always looks casually hand-held and imperfectly aligned
    /// (showing bezel/toolbar/surroundings and slight tilt/crop) while keeping ~86-96% of
    /// the screen clearly readable inside the frame.
    pub fn random<R: Rng + ?Sized>(rng: &mut R, scene: &PhotoSceneContext) -> Self {
        let is_crt = scene.crt_filter != CrtFilter::Off;
        let pose = sample_camera_pose(rng, scene);
        let optics = sample_camera_optics(rng, scene.dark_room);
        let signal = CameraSignalSample {
            interference: sample_camera_interference(rng, is_crt, pose.roll_rad),
            reflection: sample_camera_reflection(rng, scene, &pose),
        };
        let sensor = sample_camera_sensor(rng, scene.dark_room);
        assemble_camera_params(pose, optics, signal, sensor)
    }

    /// Maps a normalized output photo coordinate `coord` in `[-1.0, 1.0]^2`
    /// onto the physical monitor plane [`Uv`] where `[0.0, 1.0]^2` is the active screen.
    #[inline]
    pub fn project_photo_to_monitor_uv(&self, coord: SensorCoord, aspect: f32) -> Uv {
        let sx = coord.nx * aspect;
        let sy = coord.ny;
        let r2 = (sx * sx + sy * sy) / (aspect * aspect + 1.0).max(1.0);
        let radial = 1.0 + self.barrel_k1 * r2;
        let dx = coord.nx * radial;
        let dy = coord.ny * radial;

        let cos_r = self.roll_rad.cos();
        let sin_r = self.roll_rad.sin();
        let rx_aspect = (dx * aspect * cos_r - dy * sin_r) / aspect.max(0.1);
        let ry_aspect = dx * aspect * sin_r + dy * cos_r;

        let zx = rx_aspect * self.zoom + self.pan_x * 2.0;
        let zy = ry_aspect * self.zoom + self.pan_y * 2.0;

        let persp_denom =
            (1.0 + zx * self.yaw_rad.sin() * 0.58 + zy * self.pitch_rad.sin() * 0.58).max(0.25);
        let px = (zx / persp_denom) / self.yaw_rad.cos().max(0.5);
        let py = (zy / persp_denom) / self.pitch_rad.cos().max(0.5);

        Uv {
            u: px * 0.5 + 0.5,
            v: py * 0.5 + 0.5,
        }
    }
}

/// 2D floating-point sample coordinate for procedural noise and subpixel lookups.
#[derive(Clone, Copy, Debug)]
struct SamplePoint {
    x: f32,
    y: f32,
}

/// Integer pixel coordinate inside an output image buffer.
#[derive(Clone, Copy, Debug)]
struct PixelCoord {
    x: u32,
    y: u32,
}

/// Smoothstep transition interval `[edge0, edge1]`.
#[derive(Clone, Copy, Debug)]
struct SmoothstepRange {
    edge0: f32,
    edge1: f32,
}

/// Borrowed view of an RGBA8 pixel buffer with its dimensions.
#[derive(Clone, Copy)]
struct RgbaView<'a> {
    pixels: &'a [u8],
    dims: ImageDims,
}

impl<'a> RgbaView<'a> {
    fn from_image(img: &'a RgbaImage) -> Self {
        let (width, height) = img.dimensions();
        Self {
            pixels: img.as_raw(),
            dims: ImageDims { width, height },
        }
    }
}

/// Compact blurred ambient/bloom mipmap of the source screen for O(1) halation & bounce lookups.
struct AmbientGrid {
    cells: Vec<[f32; 3]>,
    dims: ImageDims,
}

/// Dual-scale ABS plastic grain texture tiling factors.
#[derive(Clone, Copy)]
struct GrainTileScales {
    primary: f32,
    diag_a: f32,
    diag_b: f32,
}

/// Signed distance and outward unit normal relative to the screen aperture boundary.
#[derive(Clone, Copy, Debug)]
struct ApertureSdf {
    dist: f32,
    nx: f32,
    ny: f32,
}

/// Point evaluation inputs shared by CRT and flat LCD bezel shaders.
#[derive(Clone, Copy)]
struct BezelSample {
    uv: Uv,
    aperture: ApertureSdf,
    ambient_edge: [f32; 3],
    dark_room: bool,
}

/// Radial bezel zone widths and normalized bevel progress `[0.0, 1.0]`.
#[derive(Clone, Copy)]
struct BezelGeom {
    border_w: f32,
    bevel_w: f32,
    t_bevel: f32,
}

/// Screen-edge halation, inner cowl bounce, and dark-room atmospheric halo parameters.
#[derive(Clone, Copy)]
struct BezelBounceLight {
    edge_lum: f32,
    halation_falloff: f32,
    halation_ratio: f32,
    cowl_falloff: f32,
    vid_energy: f32,
    bounce_mult: f32,
    night_halo: f32,
}

/// Aged ABS plastic surface sample for the vintage CRT bezel.
#[derive(Clone, Copy)]
struct CrtPlasticSample {
    aged_plastic: [f32; 3],
    n_med: f32,
    n_fine: f32,
}

/// Directional lighting, crest highlight, grime, and seam shading on the CRT bezel.
#[derive(Clone, Copy)]
struct CrtBezelShading {
    diffuse: f32,
    bevel_lighting: f32,
    bottom_shelf: f32,
    crest_add: f32,
    grime_factor: f32,
    outer_vignette: f32,
    pillar_seam: f32,
    chin_seam: f32,
}

/// Combined lighting inputs for CRT bezel/chassis blending.
#[derive(Clone, Copy)]
struct CrtBezelLightBundle {
    shading: CrtBezelShading,
    bounce: BezelBounceLight,
}

/// Charcoal ABS surface sample for the modern flat LCD bezel.
#[derive(Clone, Copy)]
struct LcdPlasticSample {
    charcoal: [f32; 3],
    n_med: f32,
    n_fine: f32,
}

/// Directional lighting, crest catch-light, and seam shading on the flat LCD bezel.
#[derive(Clone, Copy)]
struct LcdBezelShading {
    diffuse: f32,
    bevel_lighting: f32,
    bottom_shelf: f32,
    crest_add: f32,
    seam_shadow: f32,
    outer_vignette: f32,
    chin_seam: f32,
}

/// Combined lighting inputs for flat LCD bezel/chassis blending.
#[derive(Clone, Copy)]
struct LcdBezelLightBundle {
    shading: LcdBezelShading,
    bounce: BezelBounceLight,
}

/// Overhead twin-tube fluorescent ceiling fixture reflection specification.
#[derive(Clone, Copy)]
struct CeilingTrofferSpec {
    center_x: f32,
    center_y: f32,
    half_len: f32,
    tube_sep: f32,
    gloss: f32,
}

/// Reflected room-environment coordinates on the screen surface.
#[derive(Clone, Copy)]
struct ReflectionRay {
    rx: f32,
    ry: f32,
}

/// Bezel overhang contact-shadow parameters along the inner glass/panel border.
#[derive(Clone, Copy)]
struct OverhangShadowSpec {
    width: f32,
    base_bias: f32,
    dir_weight: f32,
    power: f32,
    strength: f32,
}

/// Monitor-plane ray hit paired with its originating sensor coordinate.
#[derive(Clone, Copy)]
struct RayHit {
    uv: Uv,
    sensor: SensorCoord,
}

/// Curved CRT faceplate geometry evaluated at a monitor-plane point.
#[derive(Clone, Copy)]
struct CrtTubeHit {
    pos_x: f32,
    pos_y: f32,
    has_warp: bool,
    curved_uv: Uv,
    aperture: ApertureSdf,
}

/// Horizontal CRT scanline coordinate, beam profile, and brightness multiplier.
#[derive(Clone, Copy)]
struct CrtScanlineSample {
    scan_coord: f32,
    beam: f32,
    scan_mult: f32,
}

/// CRT raster coordinates for slot-mask and damper-wire attenuation.
#[derive(Clone, Copy)]
struct CrtRasterCoords {
    sv: f32,
    triad_x: f32,
    scan_coord: f32,
    col_max: f32,
}

/// Inputs for CRT glass reflection evaluation.
#[derive(Clone, Copy)]
struct CrtGlassInput {
    ambient_edge: [f32; 3],
    beam: f32,
}

/// Precomputed CRT faceplate glass normal and Fresnel factors.
#[derive(Clone, Copy)]
struct CrtGlassGeom {
    pos_x: f32,
    pos_y: f32,
    glass_scale: f32,
    nx_glass: f32,
    ny_glass: f32,
    fresnel: f32,
}

/// Parameters for flat LCD bloom and off-axis IPS corner glow.
#[derive(Clone, Copy)]
struct LcdGlowConfig {
    dark_room: bool,
    view_angle_mag: f32,
}

/// Output pixel format for smartphone photo synthesis.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PhotoPixelFormat {
    Rgb8,
    Rgba8,
}

/// Four-octave procedural surface noise sample for bezel aging and brushed texture.
#[derive(Clone, Copy)]
struct BezelNoise4 {
    coarse: f32,
    med: f32,
    fine: f32,
    detail: f32,
}

/// Complete per-point CRT bezel geometry, plastic albedo, and lighting state.
#[derive(Clone, Copy)]
struct CrtBezelEval {
    geom: BezelGeom,
    plastic: CrtPlasticSample,
    light: CrtBezelLightBundle,
}

/// Complete per-point flat LCD bezel geometry, plastic albedo, and lighting state.
#[derive(Clone, Copy)]
struct LcdBezelEval {
    geom: BezelGeom,
    plastic: LcdPlasticSample,
    light: LcdBezelLightBundle,
}

/// CRT curved coordinate and scanline parameters for phosphor triad & slot-mask shading.
#[derive(Clone, Copy)]
struct CrtMaskSample {
    curved_uv: Uv,
    scan_coord: f32,
    col_max: f32,
}

#[inline]
fn luma(rgb: [f32; 3]) -> f32 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

/// Fast deterministic 2D hash returning `[0.0, 1.0)`.
#[inline]
fn hash21(pt: SamplePoint) -> f32 {
    let mut px = (pt.x * 123.34).fract();
    let mut py = (pt.y * 456.21).fract();
    if px < 0.0 {
        px += 1.0;
    }
    if py < 0.0 {
        py += 1.0;
    }
    let dot = px * (px + 45.32) + py * (py + 45.32);
    px += dot;
    py += dot;
    let r = (px * py).fract();
    if r < 0.0 {
        r + 1.0
    } else {
        r
    }
}

/// Smooth 2D value noise in `[0.0, 1.0]`.
#[inline]
fn value_noise(pt: SamplePoint) -> f32 {
    let ix = pt.x.floor();
    let iy = pt.y.floor();
    let fx = pt.x - ix;
    let fy = pt.y - iy;
    let ux = fx * fx * (3.0 - 2.0 * fx);
    let uy = fy * fy * (3.0 - 2.0 * fy);
    let a = hash21(SamplePoint { x: ix, y: iy });
    let b = hash21(SamplePoint { x: ix + 1.0, y: iy });
    let c = hash21(SamplePoint { x: ix, y: iy + 1.0 });
    let d = hash21(SamplePoint {
        x: ix + 1.0,
        y: iy + 1.0,
    });
    let ab = a + (b - a) * ux;
    let cd = c + (d - c) * ux;
    ab + (cd - ab) * uy
}

#[inline]
fn smoothstep(range: SmoothstepRange, x: f32) -> f32 {
    let t = ((x - range.edge0) / (range.edge1 - range.edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Bilinearly samples an RGBA buffer at normalized `[0.0, 1.0]` UV coordinates,
/// returning `[r, g, b]` in `[0.0, 1.0]`.
#[inline]
fn sample_rgb_bilinear(view: RgbaView<'_>, uv: Uv) -> [f32; 3] {
    let max_x = view.dims.width.saturating_sub(1);
    let max_y = view.dims.height.saturating_sub(1);
    let x = uv.u.clamp(0.0, 1.0) * (max_x as f32);
    let y = uv.v.clamp(0.0, 1.0) * (max_y as f32);
    let x0 = (x.floor() as u32).min(max_x);
    let y0 = (y.floor() as u32).min(max_y);
    let x1 = (x0 + 1).min(max_x);
    let y1 = (y0 + 1).min(max_y);
    let fx = x - (x0 as f32);
    let fy = y - (y0 as f32);

    let stride = view.dims.width;
    let i00 = ((y0 * stride + x0) as usize) * 4;
    let i10 = ((y0 * stride + x1) as usize) * 4;
    let i01 = ((y1 * stride + x0) as usize) * 4;
    let i11 = ((y1 * stride + x1) as usize) * 4;

    std::array::from_fn(|c| {
        let p00 = view.pixels[i00 + c] as f32 * (1.0 / 255.0);
        let p10 = view.pixels[i10 + c] as f32 * (1.0 / 255.0);
        let p01 = view.pixels[i01 + c] as f32 * (1.0 / 255.0);
        let p11 = view.pixels[i11 + c] as f32 * (1.0 / 255.0);
        let top = p00 + (p10 - p00) * fx;
        let bot = p01 + (p11 - p01) * fx;
        top + (bot - top) * fy
    })
}

fn downsample_screen_to_grid(source: RgbaView<'_>, dims: ImageDims) -> Vec<[f32; 3]> {
    let inv_gw = 1.0 / (dims.width.max(1) as f32);
    let inv_gh = 1.0 / (dims.height.max(1) as f32);
    let mut grid = vec![[0.0f32; 3]; (dims.width * dims.height) as usize];
    for gy in 0..dims.height {
        let v0 = (gy as f32 + 0.25) * inv_gh;
        let v1 = (gy as f32 + 0.75) * inv_gh;
        let row_base = (gy * dims.width) as usize;
        for gx in 0..dims.width {
            let u0 = (gx as f32 + 0.25) * inv_gw;
            let u1 = (gx as f32 + 0.75) * inv_gw;
            let s00 = sample_rgb_bilinear(source, Uv { u: u0, v: v0 });
            let s10 = sample_rgb_bilinear(source, Uv { u: u1, v: v0 });
            let s01 = sample_rgb_bilinear(source, Uv { u: u0, v: v1 });
            let s11 = sample_rgb_bilinear(source, Uv { u: u1, v: v1 });
            grid[row_base + gx as usize] =
                std::array::from_fn(|c| (s00[c] + s10[c] + s01[c] + s11[c]) * 0.25);
        }
    }
    grid
}

fn tent_blur_horizontal(src: &[[f32; 3]], dst: &mut [[f32; 3]], dims: ImageDims) {
    let gw = dims.width as usize;
    let max_x = dims.width as i32 - 1;
    for y in 0..dims.height as usize {
        let row = y * gw;
        for x in 0..dims.width as i32 {
            dst[row + x as usize] =
                AMBIENT_TENT_WEIGHTS
                    .iter()
                    .enumerate()
                    .fold([0.0f32; 3], |acc, (k, &wt)| {
                        let sx = (x + k as i32 - 3).clamp(0, max_x) as usize;
                        let c = src[row + sx];
                        [acc[0] + c[0] * wt, acc[1] + c[1] * wt, acc[2] + c[2] * wt]
                    });
        }
    }
}

fn tent_blur_vertical(src: &[[f32; 3]], dst: &mut [[f32; 3]], dims: ImageDims) {
    let gw = dims.width as usize;
    let max_y = dims.height as i32 - 1;
    for y in 0..dims.height as i32 {
        let dst_row = (y as usize) * gw;
        for x in 0..gw {
            dst[dst_row + x] =
                AMBIENT_TENT_WEIGHTS
                    .iter()
                    .enumerate()
                    .fold([0.0f32; 3], |acc, (k, &wt)| {
                        let sy = (y + k as i32 - 3).clamp(0, max_y) as usize;
                        let c = src[sy * gw + x];
                        [acc[0] + c[0] * wt, acc[1] + c[1] * wt, acc[2] + c[2] * wt]
                    });
        }
    }
}

impl AmbientGrid {
    /// Builds a compact blurred ambient/bloom mipmap (`dims`) of the source screen so that
    /// phosphor halation, bezel bounce light, and room ambilight spill can be sampled in O(1) time.
    fn build(source: RgbaView<'_>, dims: ImageDims) -> Self {
        let mut cells = downsample_screen_to_grid(source, dims);
        let mut temp = vec![[0.0f32; 3]; cells.len()];
        for _ in 0..2 {
            tent_blur_horizontal(&cells, &mut temp, dims);
            tent_blur_vertical(&temp, &mut cells, dims);
        }
        Self { cells, dims }
    }

    #[inline]
    fn sample(&self, uv: Uv) -> [f32; 3] {
        let max_x = self.dims.width.saturating_sub(1);
        let max_y = self.dims.height.saturating_sub(1);
        let x = uv.u.clamp(0.0, 1.0) * (max_x as f32);
        let y = uv.v.clamp(0.0, 1.0) * (max_y as f32);
        let x0 = (x.floor() as u32).min(max_x);
        let y0 = (y.floor() as u32).min(max_y);
        let x1 = (x0 + 1).min(max_x);
        let y1 = (y0 + 1).min(max_y);
        let fx = x - (x0 as f32);
        let fy = y - (y0 as f32);

        let gw = self.dims.width;
        let c00 = self.cells[(y0 * gw + x0) as usize];
        let c10 = self.cells[(y0 * gw + x1) as usize];
        let c01 = self.cells[(y1 * gw + x0) as usize];
        let c11 = self.cells[(y1 * gw + x1) as usize];

        std::array::from_fn(|i| {
            let top = c00[i] + (c10[i] - c00[i]) * fx;
            let bot = c01[i] + (c11[i] - c01[i]) * fx;
            top + (bot - top) * fy
        })
    }
}

/// Evaluates the twin-tube modular overhead fluorescent ceiling light reflection on curved glass.
#[inline]
fn eval_ceiling_troffer(spec: CeilingTrofferSpec, ray: ReflectionRay) -> f32 {
    let dx = (ray.rx - spec.center_x).abs();
    let end_soft = 0.05 * (1.0 - 0.5 * spec.gloss) + 0.014;
    let h_mask = (1.0 - (dx - (spec.half_len - end_soft)) / end_soft).clamp(0.0, 1.0);
    let y_top = spec.center_y + spec.tube_sep * 0.5;
    let y_bot = spec.center_y - spec.tube_sep * 0.5;
    let sigma = 0.019 * (1.0 - 0.72 * spec.gloss) + 0.006;
    let tube_top = (-0.5 * ((ray.ry - y_top) / sigma).powi(2)).exp();
    let tube_bot = (-0.5 * ((ray.ry - y_bot) / sigma).powi(2)).exp();
    let housing_sigma = spec.tube_sep * 1.2;
    let housing_glow = (-0.5 * ((ray.ry - spec.center_y) / housing_sigma).powi(2)).exp()
        * (0.16 * (1.0 - 0.35 * spec.gloss));
    (tube_top + tube_bot + housing_glow) * h_mask
}

/// Evaluates the Euclidean rounded-rectangle signed distance field and outward normal
/// for the `[0.0, 1.0]^2` screen aperture with corner radius `r_corner`.
#[inline]
fn eval_rounded_rect_aperture(uv: Uv, r_corner: f32) -> ApertureSdf {
    let qx = (uv.u - 0.5).abs() - (0.5 - r_corner);
    let qy = (uv.v - 0.5).abs() - (0.5 - r_corner);
    let max_qx = qx.max(0.0);
    let max_qy = qy.max(0.0);
    let len_max_q = max_qx.hypot(max_qy);
    let dist = qx.max(qy).min(0.0) + len_max_q - r_corner;
    let (nx_dir, ny_dir) = if len_max_q > 1e-4 {
        (max_qx / len_max_q, max_qy / len_max_q)
    } else if qx > qy {
        (1.0, 0.0)
    } else {
        (0.0, 1.0)
    };
    ApertureSdf {
        dist,
        nx: nx_dir * (uv.u - 0.5).signum(),
        ny: ny_dir * (uv.v - 0.5).signum(),
    }
}

/// Samples dual-scale stochastic ABS pebble grain from the bezel atlas.
#[inline]
fn sample_bezel_grain(uv: Uv, atlas: RgbaView<'_>, scales: GrainTileScales) -> [f32; 3] {
    let tile1 = Uv {
        u: 0.51 + (uv.u * scales.primary).rem_euclid(1.0) * 0.22,
        v: 0.26 + (uv.v * scales.primary).rem_euclid(1.0) * 0.22,
    };
    let tile2 = Uv {
        u: 0.51 + (uv.u * scales.diag_a + uv.v * scales.diag_b).rem_euclid(1.0) * 0.22,
        v: 0.26 + (-uv.u * scales.diag_b + uv.v * scales.diag_a).rem_euclid(1.0) * 0.22,
    };
    let g1 = sample_rgb_bilinear(atlas, tile1);
    let g2 = sample_rgb_bilinear(atlas, tile2);
    [
        (g1[0] + g2[0]) * 0.5,
        (g1[1] + g2[1]) * 0.5,
        (g1[2] + g2[2]) * 0.5,
    ]
}

#[inline]
fn eval_bezel_diffuse(aperture: ApertureSdf, slope_angle: f32) -> f32 {
    let nbx = -aperture.nx * slope_angle;
    let nby = aperture.ny * slope_angle;
    let nbz = (1.0 - nbx * nbx - nby * nby).max(0.01).sqrt();
    (nbx * (-0.281) + nby * 0.653 + nbz * 0.703).clamp(0.0, 1.0)
}

fn sample_crt_aging_noise(uv: Uv) -> BezelNoise4 {
    BezelNoise4 {
        coarse: value_noise(SamplePoint {
            x: uv.u * 4.5,
            y: uv.v * 4.5,
        }),
        med: value_noise(SamplePoint {
            x: uv.u * 14.0,
            y: uv.v * 14.0,
        }),
        fine: value_noise(SamplePoint {
            x: uv.u * 48.0,
            y: uv.v * 48.0,
        }),
        detail: value_noise(SamplePoint {
            x: uv.u * 155.0,
            y: uv.v * 155.0,
        }),
    }
}

fn sample_crt_bezel_plastic(sample: &BezelSample, atlas: RgbaView<'_>) -> CrtPlasticSample {
    let grain_rgb = sample_bezel_grain(sample.uv, atlas, CRT_GRAIN_SCALES);
    let noise = sample_crt_aging_noise(sample.uv);
    let organic_stain = noise.coarse * 0.50 + noise.med * 0.35 + noise.fine * 0.15;

    let base_putty = [0.67f32, 0.64f32, 0.57f32];
    let aged_yellow = [0.76f32, 0.70f32, 0.48f32];
    let tobacco_tar = [0.52f32, 0.40f32, 0.22f32];
    let grain_ref = [0.60f32, 0.58f32, 0.50f32];

    let uv_exposure = ((1.0 - sample.uv.v.clamp(0.0, 1.0)).powf(1.3) * 0.75
        + (1.0 - sample.uv.u.clamp(0.0, 1.0)) * 0.25)
        .clamp(0.0, 1.0);
    let yellowing = (uv_exposure * 0.45 + organic_stain * 0.35 + 0.10).clamp(0.0, 1.0);
    let smoke_condense = ((organic_stain - 0.40) * 2.0).clamp(0.0, 1.0);
    let smoke_amount = smoke_condense * (0.50 + 0.50 * sample.aperture.ny.max(0.0)) * 0.24;

    let grain_scale = if sample.dark_room { 0.85 } else { 1.0 };
    let grit_mod = (noise.detail - 0.5) * 0.055 * grain_scale;
    let aged_plastic = std::array::from_fn(|c| {
        let p_yellow = base_putty[c] + (aged_yellow[c] - base_putty[c]) * yellowing;
        let p_smoke = p_yellow + (tobacco_tar[c] - p_yellow) * smoke_amount;
        let g_mod = (grain_rgb[c] - grain_ref[c]) * 0.35 * grain_scale;
        (p_smoke + g_mod + grit_mod).clamp(0.0, 1.0)
    });

    CrtPlasticSample {
        aged_plastic,
        n_med: noise.med,
        n_fine: noise.fine,
    }
}

fn compute_crt_bezel_grime(sample: &BezelSample, geom: BezelGeom, n_fine: f32) -> f32 {
    let ap = sample.aperture;
    let seam_grime = (-0.5 * ((ap.dist - geom.border_w) / 0.0032).powi(2)).exp() * 0.55;
    let cowl_grime = ((1.0 - geom.t_bevel) * 0.35
        + ap.ny.max(0.0) * (1.0 - geom.t_bevel).powi(2) * 0.25)
        .clamp(0.0, 0.60);
    if sample.dark_room {
        (seam_grime * 0.20 + (1.0 - geom.t_bevel) * 0.10).clamp(0.0, 0.30) * 0.15
    } else {
        (seam_grime + cowl_grime * (0.60 + 0.40 * n_fine)).clamp(0.0, 0.80)
    }
}

fn compute_crt_chassis_seams(sample: &BezelSample, geom: BezelGeom) -> (f32, f32) {
    let d_ap = sample.aperture.dist;
    let pillar_seam = if d_ap > geom.bevel_w {
        let dl = (sample.uv.u - (-0.056)).abs();
        let dr = (sample.uv.u - 1.056).abs();
        (-0.5 * (dl.min(dr) / 0.0018).powi(2)).exp() * 0.18
    } else {
        0.0
    };
    let chin_seam = if d_ap > geom.bevel_w && sample.uv.v > 1.045 {
        (-0.5 * ((sample.uv.v - 1.062) / 0.0020).powi(2)).exp() * 0.15
    } else {
        0.0
    };
    (pillar_seam, chin_seam)
}

fn compute_crt_bezel_shading(
    sample: &BezelSample,
    geom: BezelGeom,
    n_fine: f32,
) -> CrtBezelShading {
    let ap = sample.aperture;
    let dark = sample.dark_room;
    let diffuse = eval_bezel_diffuse(ap, 0.62);
    let cavity_ao = 0.45 + 0.55 * geom.t_bevel.powf(0.75);
    let bevel_lighting = if dark {
        0.12 + diffuse * 0.12
    } else {
        (0.35 + diffuse * 0.85) * cavity_ao
    };
    let bottom_shelf =
        ap.ny.max(0.0) * geom.t_bevel * geom.t_bevel * if dark { 0.18 } else { 0.35 };
    let crest_ridge = (-0.5 * ((geom.t_bevel - 0.97) / 0.028).powi(2)).exp();
    let crest_dir = (ap.nx * 0.40 - ap.ny * 0.75).clamp(0.0, 1.0);
    let crest_add = crest_ridge * crest_dir * if dark { 0.35 } else { 1.0 };
    let outer_vignette = (1.0 - (ap.dist - geom.bevel_w).max(0.0) * 0.85).clamp(0.82, 1.0);
    let (pillar_seam, chin_seam) = compute_crt_chassis_seams(sample, geom);

    CrtBezelShading {
        diffuse,
        bevel_lighting,
        bottom_shelf,
        crest_add,
        grime_factor: compute_crt_bezel_grime(sample, geom, n_fine),
        outer_vignette,
        pillar_seam,
        chin_seam,
    }
}

fn compute_crt_bezel_bounce(sample: &BezelSample, geom: BezelGeom) -> BezelBounceLight {
    let dark = sample.dark_room;
    let d_ap = sample.aperture.dist;
    let edge_lum = luma(sample.ambient_edge);
    let halation_falloff = (-d_ap.max(0.0) / 0.010).exp();
    let halation_ratio = if dark { 0.36 } else { 0.20 };
    let cowl_falloff = if d_ap < geom.bevel_w {
        (1.0 - geom.t_bevel).powf(2.2)
    } else {
        0.0
    };
    let vid_energy = (0.60 + 1.20 * edge_lum).clamp(0.60, 1.80);
    let bounce_mult = if dark { 0.38 } else { 0.50 };
    let night_halo = if dark {
        (-d_ap.max(0.0) * 18.0).exp() * 0.075 * edge_lum.powf(1.2)
    } else {
        0.0
    };
    BezelBounceLight {
        edge_lum,
        halation_falloff,
        halation_ratio,
        cowl_falloff,
        vid_energy,
        bounce_mult,
        night_halo,
    }
}

fn eval_crt_bevel_color(sample: &BezelSample, ctx: &CrtBezelEval) -> [f32; 3] {
    let crevice_soot = [0.14f32, 0.13f32, 0.11f32];
    let crest_rgb = [0.14f32, 0.14f32, 0.11f32];
    let sh = ctx.light.shading;
    let bn = ctx.light.bounce;
    let dark = sample.dark_room;

    std::array::from_fn(|c| {
        let base_c = ctx.plastic.aged_plastic[c];
        let plastic_bevel = if dark { base_c * 0.22 } else { base_c };
        let soot = if dark {
            crevice_soot[c] * 0.20
        } else {
            crevice_soot[c]
        };
        let lit_bevel = plastic_bevel
            * (sh.bevel_lighting + sh.bottom_shelf)
            * (0.75 + 0.25 * ctx.geom.t_bevel)
            + crest_rgb[c] * sh.crest_add;
        let surface_plastic = lit_bevel + (soot - lit_bevel) * sh.grime_factor;

        let bounce_tint = bn.edge_lum * 0.60 + sample.ambient_edge[c] * 0.40;
        let ambient_glow_c = bounce_tint * bn.vid_energy * (bn.bounce_mult * bn.cowl_falloff);
        let surface_refl = if dark {
            base_c * 0.75 + 0.25
        } else {
            base_c * 0.85 + 0.15
        };
        let halation_c = (bn.edge_lum * 0.40 + sample.ambient_edge[c] * 0.60)
            * (bn.halation_ratio * bn.halation_falloff);
        surface_plastic + ambient_glow_c * surface_refl + halation_c
    })
}

fn blend_crt_bezel_and_chassis(sample: &BezelSample, ctx: &CrtBezelEval) -> [f32; 3] {
    let bevel_col = eval_crt_bevel_color(sample, ctx);
    let t_bevel_blend = smoothstep(
        SmoothstepRange {
            edge0: ctx.geom.bevel_w - 0.0015,
            edge1: ctx.geom.bevel_w + 0.0015,
        },
        sample.aperture.dist,
    );
    let sh = ctx.light.shading;
    let bn = ctx.light.bounce;
    let chassis_atten = sh.outer_vignette * (1.0 - sh.pillar_seam) * (1.0 - sh.chin_seam);

    std::array::from_fn(|c| {
        let base_chassis = ctx.plastic.aged_plastic[c] * chassis_atten;
        let chassis_col = if sample.dark_room {
            base_chassis * 0.022
                + (bn.edge_lum * 0.35 + sample.ambient_edge[c] * 0.65) * bn.night_halo
        } else {
            base_chassis
        };
        bevel_col[c] + (chassis_col - bevel_col[c]) * t_bevel_blend
    })
}

fn crt_shelf_dust_density(sample: &BezelSample, ctx: &CrtBezelEval) -> f32 {
    let ap = sample.aperture;
    let geom = ctx.geom;
    if !(ap.ny > 0.15 && ap.dist > geom.border_w && ap.dist < geom.bevel_w) {
        return 0.0;
    }
    let in_inlet = ((ap.dist - geom.border_w) / 0.0022).clamp(0.0, 1.0)
        * ((geom.bevel_w - ap.dist) / 0.0022).clamp(0.0, 1.0);
    let shelf_gravity = ap.ny.clamp(0.0, 1.0).powf(1.9);
    let shelf_profile = (geom.t_bevel / 0.09).clamp(0.0, 1.0)
        * ((1.0 - geom.t_bevel) / 0.16).clamp(0.0, 1.0).powf(0.55);
    in_inlet
        * shelf_gravity
        * shelf_profile
        * (0.65 + 0.25 * ctx.plastic.n_med + 0.10 * ctx.plastic.n_fine)
        * 1.45
}

fn apply_crt_shelf_dust(
    frame_plastic: [f32; 3],
    sample: &BezelSample,
    ctx: &CrtBezelEval,
) -> [f32; 3] {
    let dust_density = crt_shelf_dust_density(sample, ctx);
    if dust_density <= 0.002 {
        return frame_plastic;
    }
    let dark = sample.dark_room;
    let dust_ao = 0.45 + 0.55 * ctx.geom.t_bevel.powf(0.55);
    let dust_albedo = [0.69f32, 0.67f32, 0.62f32];
    let dust_alpha = (dust_density * if dark { 0.65 } else { 0.82 }).clamp(0.0, 0.85);
    let edge_lum = ctx.light.bounce.edge_lum;
    let diffuse = ctx.light.shading.diffuse;

    std::array::from_fn(|c| {
        let dust_room = if dark {
            dust_albedo[c] * (0.06 + 0.08 * diffuse) * dust_ao
        } else {
            dust_albedo[c] * (0.40 + 0.60 * diffuse) * dust_ao
        };
        let dust_crt = (edge_lum * 0.70 + sample.ambient_edge[c] * 0.30)
            * edge_lum.powf(1.3)
            * if dark { 0.22 } else { 0.12 };
        let dust_lit = dust_room + dust_crt;
        frame_plastic[c] + (dust_lit - frame_plastic[c]) * dust_alpha
    })
}

fn blend_crt_gasket(
    frame_plastic: [f32; 3],
    sample: &BezelSample,
    geom: BezelGeom,
    bounce: &BezelBounceLight,
) -> [f32; 3] {
    let t_gasket = smoothstep(
        SmoothstepRange {
            edge0: geom.border_w - 0.0010,
            edge1: geom.border_w + 0.0010,
        },
        sample.aperture.dist,
    );
    let gasket_base = [0.038f32, 0.038f32, 0.042f32];
    std::array::from_fn(|c| {
        let gasket_toned = if sample.dark_room {
            gasket_base[c] * 0.58
        } else {
            gasket_base[c]
        };
        let halation_c = (bounce.edge_lum * 0.40 + sample.ambient_edge[c] * 0.60)
            * (bounce.halation_ratio * bounce.halation_falloff);
        let gasket_lit = gasket_toned + halation_c;
        (gasket_lit + (frame_plastic[c] - gasket_lit) * t_gasket).clamp(0.0, 1.0)
    })
}

/// Evaluates the vintage CRT monitor bezel and 3D recessed inner bevel matching `fs_retro_frame.glsl`
/// (continuous bezel surface without branding, knobs, switches, LEDs, or outer wall background).
fn eval_crt_bezel_and_room(sample: &BezelSample, atlas: RgbaView<'_>) -> [f32; 3] {
    let border_w = 0.0048f32;
    let bevel_w = 0.039f32 * (1.0 + sample.aperture.ny.max(0.0) * 0.25);
    let t_bevel =
        ((sample.aperture.dist - border_w) / (bevel_w - border_w).max(0.001)).clamp(0.0, 1.0);
    let geom = BezelGeom {
        border_w,
        bevel_w,
        t_bevel,
    };

    let plastic = sample_crt_bezel_plastic(sample, atlas);
    let ctx = CrtBezelEval {
        geom,
        plastic,
        light: CrtBezelLightBundle {
            shading: compute_crt_bezel_shading(sample, geom, plastic.n_fine),
            bounce: compute_crt_bezel_bounce(sample, geom),
        },
    };
    let blended = blend_crt_bezel_and_chassis(sample, &ctx);
    let dusted = apply_crt_shelf_dust(blended, sample, &ctx);
    blend_crt_gasket(dusted, sample, geom, &ctx.light.bounce)
}

fn sample_lcd_surface_noise(uv: Uv) -> BezelNoise4 {
    BezelNoise4 {
        coarse: value_noise(SamplePoint {
            x: uv.u * 5.0,
            y: uv.v * 5.0,
        }),
        med: value_noise(SamplePoint {
            x: uv.u * 18.0,
            y: uv.v * 18.0,
        }),
        fine: value_noise(SamplePoint {
            x: uv.u * 62.0,
            y: uv.v * 62.0,
        }),
        detail: value_noise(SamplePoint {
            x: uv.u * 35.0,
            y: uv.v * 210.0,
        }),
    }
}

fn sample_lcd_charcoal_plastic(sample: &BezelSample, atlas: RgbaView<'_>) -> LcdPlasticSample {
    let grain_rgb = sample_bezel_grain(sample.uv, atlas, LCD_GRAIN_SCALES);
    let noise = sample_lcd_surface_noise(sample.uv);
    let base_charcoal = [0.168f32, 0.174f32, 0.186f32];
    let uv_exposure = ((1.0 - sample.uv.v.clamp(0.0, 1.0)).powf(1.2) * 0.72
        + (1.0 - sample.uv.u.clamp(0.0, 1.0)) * 0.28)
        .clamp(0.0, 1.0);
    let grain_ref = [0.60f32, 0.58f32, 0.50f32];
    let grain_scale = if sample.dark_room { 0.75 } else { 1.0 };
    let brush_mod = ((noise.detail - 0.5) * 0.018 + (noise.fine - 0.5) * 0.014) * grain_scale;

    let charcoal = std::array::from_fn(|c| {
        let g_mod = (grain_rgb[c] - grain_ref[c]) * 0.11 * grain_scale;
        let top_sheen = uv_exposure * 0.035 + (noise.coarse - 0.5) * 0.012;
        (base_charcoal[c] + top_sheen + g_mod + brush_mod).clamp(0.02, 1.0)
    });

    LcdPlasticSample {
        charcoal,
        n_med: noise.med,
        n_fine: noise.fine,
    }
}

fn compute_lcd_bezel_shading(sample: &BezelSample, geom: BezelGeom) -> LcdBezelShading {
    let ap = sample.aperture;
    let dark = sample.dark_room;
    let diffuse = eval_bezel_diffuse(ap, 0.68);
    let cavity_ao = 0.42 + 0.58 * geom.t_bevel.powf(0.75);
    let bevel_lighting = if dark {
        0.10 + diffuse * 0.10
    } else {
        (0.32 + diffuse * 0.88) * cavity_ao
    };
    let bottom_shelf =
        ap.ny.max(0.0) * geom.t_bevel * geom.t_bevel * if dark { 0.16 } else { 0.38 };
    let crest_ridge = (-0.5 * ((geom.t_bevel - 0.96) / 0.032).powi(2)).exp();
    let crest_dir = (ap.nx * 0.35 - ap.ny * 0.78 + 0.25).clamp(0.0, 1.0);
    let crest_add = crest_ridge * crest_dir * if dark { 0.30 } else { 1.0 };
    let seam_shadow = (-0.5 * ((ap.dist - geom.border_w) / 0.0018).powi(2)).exp()
        * if dark { 0.25 } else { 0.48 };
    let outer_vignette = (1.0 - (ap.dist - geom.bevel_w).max(0.0) * 0.75).clamp(0.84, 1.0);
    let chin_seam = if ap.dist > geom.bevel_w && sample.uv.v > 1.032 {
        (-0.5 * ((sample.uv.v - 1.044) / 0.0016).powi(2)).exp() * 0.16
    } else {
        0.0
    };
    LcdBezelShading {
        diffuse,
        bevel_lighting,
        bottom_shelf,
        crest_add,
        seam_shadow,
        outer_vignette,
        chin_seam,
    }
}

fn compute_lcd_bezel_bounce(sample: &BezelSample, geom: BezelGeom) -> BezelBounceLight {
    let dark = sample.dark_room;
    let d_ap = sample.aperture.dist;
    let edge_lum = luma(sample.ambient_edge);
    let halation_falloff = (-d_ap.max(0.0) / 0.0085).exp();
    let halation_ratio = if dark { 0.32 } else { 0.16 };
    let cowl_falloff = if d_ap < geom.bevel_w {
        (1.0 - geom.t_bevel).powf(2.2)
    } else {
        0.0
    };
    let vid_energy = (0.55 + 1.15 * edge_lum).clamp(0.55, 1.70);
    let bounce_mult = if dark { 0.40 } else { 0.52 };
    let night_halo = if dark {
        (-d_ap.max(0.0) * 20.0).exp() * 0.065 * edge_lum.powf(1.2)
    } else {
        0.0
    };
    BezelBounceLight {
        edge_lum,
        halation_falloff,
        halation_ratio,
        cowl_falloff,
        vid_energy,
        bounce_mult,
        night_halo,
    }
}

fn eval_lcd_bevel_color(sample: &BezelSample, ctx: &LcdBezelEval) -> [f32; 3] {
    let crest_rgb = [0.095f32, 0.100f32, 0.108f32];
    let sh = ctx.light.shading;
    let bn = ctx.light.bounce;
    let dark = sample.dark_room;

    std::array::from_fn(|c| {
        let base_c = ctx.plastic.charcoal[c];
        let plastic_bevel = if dark { base_c * 0.24 } else { base_c };
        let lit_bevel = (plastic_bevel
            * (sh.bevel_lighting + sh.bottom_shelf)
            * (0.76 + 0.24 * ctx.geom.t_bevel)
            + crest_rgb[c] * sh.crest_add)
            * (1.0 - sh.seam_shadow);

        let bounce_tint = bn.edge_lum * 0.55 + sample.ambient_edge[c] * 0.45;
        let ambient_glow_c = bounce_tint * bn.vid_energy * (bn.bounce_mult * bn.cowl_falloff);
        let surface_refl = base_c * 0.85 + 0.18;
        let halation_c = (bn.edge_lum * 0.40 + sample.ambient_edge[c] * 0.60)
            * (bn.halation_ratio * bn.halation_falloff);
        lit_bevel + ambient_glow_c * surface_refl + halation_c
    })
}

fn blend_lcd_bezel_and_chassis(sample: &BezelSample, ctx: &LcdBezelEval) -> [f32; 3] {
    let bevel_col = eval_lcd_bevel_color(sample, ctx);
    let t_bevel_blend = smoothstep(
        SmoothstepRange {
            edge0: ctx.geom.bevel_w - 0.0012,
            edge1: ctx.geom.bevel_w + 0.0012,
        },
        sample.aperture.dist,
    );
    let sh = ctx.light.shading;
    let bn = ctx.light.bounce;
    let chassis_atten = sh.outer_vignette * (1.0 - sh.chin_seam);

    std::array::from_fn(|c| {
        let base_chassis = ctx.plastic.charcoal[c] * chassis_atten;
        let chassis_col = if sample.dark_room {
            base_chassis * 0.11
                + (bn.edge_lum * 0.35 + sample.ambient_edge[c] * 0.65) * bn.night_halo
        } else {
            base_chassis
        };
        bevel_col[c] + (chassis_col - bevel_col[c]) * t_bevel_blend
    })
}

fn lcd_shelf_dust_density(sample: &BezelSample, ctx: &LcdBezelEval) -> f32 {
    let ap = sample.aperture;
    let geom = ctx.geom;
    if !(ap.ny > 0.15 && ap.dist > geom.border_w && ap.dist < geom.bevel_w) {
        return 0.0;
    }
    let in_inlet = ((ap.dist - geom.border_w) / 0.0015).clamp(0.0, 1.0)
        * ((geom.bevel_w - ap.dist) / 0.0015).clamp(0.0, 1.0);
    let shelf_gravity = ap.ny.clamp(0.0, 1.0).powf(2.0);
    let shelf_profile = (geom.t_bevel / 0.12).clamp(0.0, 1.0)
        * ((1.0 - geom.t_bevel) / 0.20).clamp(0.0, 1.0).powf(0.6);
    in_inlet
        * shelf_gravity
        * shelf_profile
        * (0.60 + 0.28 * ctx.plastic.n_med + 0.12 * ctx.plastic.n_fine)
        * 0.95
}

fn apply_lcd_shelf_dust(
    frame_plastic: [f32; 3],
    sample: &BezelSample,
    ctx: &LcdBezelEval,
) -> [f32; 3] {
    let dust_density = lcd_shelf_dust_density(sample, ctx);
    if dust_density <= 0.002 {
        return frame_plastic;
    }
    let dark = sample.dark_room;
    let dust_albedo = [0.46f32, 0.47f32, 0.49f32];
    let dust_alpha = (dust_density * if dark { 0.45 } else { 0.65 }).clamp(0.0, 0.65);
    let edge_lum = ctx.light.bounce.edge_lum;
    let diffuse = ctx.light.shading.diffuse;

    std::array::from_fn(|c| {
        let dust_room = if dark {
            dust_albedo[c] * (0.05 + 0.07 * diffuse)
        } else {
            dust_albedo[c] * (0.35 + 0.55 * diffuse)
        };
        let dust_lit = dust_room + (edge_lum * 0.6 + sample.ambient_edge[c] * 0.4) * 0.08;
        frame_plastic[c] + (dust_lit - frame_plastic[c]) * dust_alpha
    })
}

fn blend_lcd_matrix_border(
    frame_plastic: [f32; 3],
    sample: &BezelSample,
    geom: BezelGeom,
    bounce: &BezelBounceLight,
) -> [f32; 3] {
    let t_border = smoothstep(
        SmoothstepRange {
            edge0: geom.border_w - 0.0008,
            edge1: geom.border_w + 0.0008,
        },
        sample.aperture.dist,
    );
    let border_base = if sample.dark_room {
        [0.014f32, 0.015f32, 0.018f32]
    } else {
        [0.028f32, 0.030f32, 0.035f32]
    };
    std::array::from_fn(|c| {
        let halation_c = (bounce.edge_lum * 0.40 + sample.ambient_edge[c] * 0.60)
            * (bounce.halation_ratio * bounce.halation_falloff);
        let border_lit = border_base[c] + halation_c;
        (border_lit + (frame_plastic[c] - border_lit) * t_border).clamp(0.0, 1.0)
    })
}

/// Evaluates a photorealistic modern flat-panel LCD/IPS monitor bezel with a recessed black
/// glass panel matrix border, 3D angled inner bezel chamfer, real dual-scale ABS micro-grain
/// texture from `nec_pc98_bezel.png` in matte dark charcoal/graphite, and real-time screen-edge
/// bounce lighting (no fake procedural titlebars, taskbars, stands, or wall background).
fn eval_flat_lcd_bezel(sample: &BezelSample, atlas: RgbaView<'_>) -> [f32; 3] {
    let border_w = 0.0042f32;
    let bevel_w = 0.021f32 * (1.0 + sample.aperture.ny.max(0.0) * 0.22);
    let t_bevel =
        ((sample.aperture.dist - border_w) / (bevel_w - border_w).max(0.001)).clamp(0.0, 1.0);
    let geom = BezelGeom {
        border_w,
        bevel_w,
        t_bevel,
    };

    let plastic = sample_lcd_charcoal_plastic(sample, atlas);
    let ctx = LcdBezelEval {
        geom,
        plastic,
        light: LcdBezelLightBundle {
            shading: compute_lcd_bezel_shading(sample, geom),
            bounce: compute_lcd_bezel_bounce(sample, geom),
        },
    };
    let blended = blend_lcd_bezel_and_chassis(sample, &ctx);
    let dusted = apply_lcd_shelf_dust(blended, sample, &ctx);
    blend_lcd_matrix_border(dusted, sample, geom, &ctx.light.bounce)
}

#[derive(Clone, Copy)]
struct PrecomputedCameraTrig {
    inv_barrel_norm: f32,
    cos_r: f32,
    sin_r: f32,
    inv_aspect: f32,
    sin_yaw_persp: f32,
    sin_pitch_persp: f32,
    inv_cos_yaw: f32,
    inv_cos_pitch: f32,
    cos_m: f32,
    sin_m: f32,
    view_angle_mag: f32,
}

impl PrecomputedCameraTrig {
    fn new(params: &PhotoCameraParams, aspect: f32) -> Self {
        Self {
            inv_barrel_norm: 1.0 / (aspect * aspect + 1.0).max(1.0),
            cos_r: params.roll_rad.cos(),
            sin_r: params.roll_rad.sin(),
            inv_aspect: 1.0 / aspect.max(0.1),
            sin_yaw_persp: params.yaw_rad.sin() * 0.58,
            sin_pitch_persp: params.pitch_rad.sin() * 0.58,
            inv_cos_yaw: 1.0 / params.yaw_rad.cos().max(0.5),
            inv_cos_pitch: 1.0 / params.pitch_rad.cos().max(0.5),
            cos_m: params.moire_angle_rad.cos(),
            sin_m: params.moire_angle_rad.sin(),
            view_angle_mag: (params.yaw_rad.hypot(params.pitch_rad) * 4.0).clamp(0.18, 0.75),
        }
    }

    #[inline(always)]
    fn project_uv(&self, params: &PhotoCameraParams, coord: SensorCoord, aspect: f32) -> Uv {
        let sx = coord.nx * aspect;
        let r2 = (sx * sx + coord.ny * coord.ny) * self.inv_barrel_norm;
        let radial = 1.0 + params.barrel_k1 * r2;
        let dx = coord.nx * radial;
        let dy = coord.ny * radial;

        let rx_aspect = (dx * aspect * self.cos_r - dy * self.sin_r) * self.inv_aspect;
        let ry_aspect = dx * aspect * self.sin_r + dy * self.cos_r;

        let zx = rx_aspect * params.zoom + params.pan_x * 2.0;
        let zy = ry_aspect * params.zoom + params.pan_y * 2.0;

        let persp_denom = (1.0 + zx * self.sin_yaw_persp + zy * self.sin_pitch_persp).max(0.25);
        let px = (zx / persp_denom) * self.inv_cos_yaw;
        let py = (zy / persp_denom) * self.inv_cos_pitch;

        Uv {
            u: px * 0.5 + 0.5,
            v: py * 0.5 + 0.5,
        }
    }
}

fn crt_corner_radius(scene: &PhotoSceneContext) -> f32 {
    match scene.crt_filter {
        CrtFilter::Halo => {
            let eff = if scene.corner_size > 0.0005 {
                scene.corner_size
            } else {
                scene.halo.corner_size
            };
            eff.clamp(0.003, 0.08)
        }
        CrtFilter::Beam => {
            let eff = if scene.corner_size > 0.0005 {
                scene.corner_size
            } else {
                scene.beam.corner_size
            };
            eff.clamp(0.003, 0.08)
        }
        _ if scene.corner_size > 0.001 => scene.corner_size.clamp(0.004, 0.08),
        _ => 0.035,
    }
}

fn eval_crt_tube_hit(uv: Uv, scene: &PhotoSceneContext) -> CrtTubeHit {
    let pos_x = uv.u * 2.0 - 1.0;
    let pos_y = uv.v * 2.0 - 1.0;
    let has_warp = scene_has_crt_warp(scene);
    let (warp_x, warp_y) = match (has_warp, scene.crt_filter) {
        (false, _) => (0.0, 0.0),
        (true, CrtFilter::Beam) => (scene.warp[0] + 0.004, scene.warp[1] + 0.004),
        (true, _) => (scene.warp[0].max(0.036), scene.warp[1].max(0.046)),
    };
    let curved_uv = Uv {
        u: (pos_x * (1.0 + pos_y * pos_y * warp_x)) * 0.5 + 0.5,
        v: (pos_y * (1.0 + pos_x * pos_x * warp_y)) * 0.5 + 0.5,
    };
    let aperture = eval_rounded_rect_aperture(curved_uv, crt_corner_radius(scene));
    CrtTubeHit {
        pos_x,
        pos_y,
        has_warp,
        curved_uv,
        aperture,
    }
}

#[inline]
fn apply_bezel_overhang_shadow(
    col: [f32; 3],
    aperture: ApertureSdf,
    spec: OverhangShadowSpec,
) -> [f32; 3] {
    if aperture.dist <= -spec.width {
        return col;
    }
    let falloff = ((aperture.dist + spec.width) / spec.width).clamp(0.0, 1.0);
    let dir_bias = spec.base_bias
        + spec.dir_weight * ((-aperture.ny * 0.5 + 0.5) * 0.65 + (-aperture.nx * 0.5 + 0.5) * 0.35);
    let shadow_alpha = falloff.powf(spec.power) * spec.strength * dir_bias;
    let keep = 1.0 - shadow_alpha;
    col.map(|c| c * keep)
}

fn eval_crt_scanline(
    sv: f32,
    col_max: f32,
    dims: ImageDims,
    scene: &PhotoSceneContext,
) -> CrtScanlineSample {
    let scan_count = if dims.width.max(dims.height) >= 320 {
        480.0f32
    } else {
        (dims.height as f32 * 0.40).clamp(32.0, 56.0)
    };
    let scan_coord = sv * scan_count;
    let cos_wave = 0.5 - 0.5 * (scan_coord.fract() * std::f32::consts::TAU).cos();
    let beam_tightness = match scene.crt_filter {
        CrtFilter::Halo => ((scene.halo.beam_min - 1.30) / 0.85).clamp(0.0, 1.2),
        CrtFilter::Beam => ((scene.beam.beam_min - 1.20) / 0.85).clamp(0.0, 1.2),
        _ => 0.6,
    };
    let beam = cos_wave.powf((0.96 + 0.12 * beam_tightness) - 0.32 * col_max);
    let trough = (0.91 - 0.02 * beam_tightness) + 0.05 * col_max;
    let peak = 1.025 - 0.01 * col_max;
    let raw_scan = trough + (peak - trough) * beam;
    let scan_mult = if scene.crt_filter == CrtFilter::Beam {
        let s = (scene.beam.scanline_strength / 0.35).clamp(0.0, 1.25);
        let raw_mean = 0.5 * (trough + peak);
        (1.0 + (raw_scan - raw_mean) * s).max(0.0)
    } else {
        raw_scan
    };
    CrtScanlineSample {
        scan_coord,
        beam,
        scan_mult,
    }
}

fn eval_crt_slot_bridge(raster: CrtRasterCoords, scene: &PhotoSceneContext) -> f32 {
    let slot_strength = match scene.crt_filter {
        CrtFilter::Halo => ((scene.halo.slotmask + scene.halo.slotmask1) * 0.5).clamp(0.10, 0.60),
        CrtFilter::Beam => scene.beam.slot_mask.clamp(0.05, 0.60),
        _ => 0.30,
    };
    let slot_pitch = match scene.crt_filter {
        CrtFilter::Halo => (scene.halo.double_slot / 2.0).clamp(0.5, 2.0),
        CrtFilter::Beam => (scene.beam.double_slot / 2.0).clamp(0.5, 2.0),
        _ => 1.0,
    };
    let slot_col = (raster.triad_x * 2.0).floor() as i32;
    let stagger = if (slot_col & 1) != 0 { 1.0 } else { 0.0 };
    let slot_row = ((raster.scan_coord / slot_pitch + stagger) * 0.5).fract();
    1.0 - (1.0 - (slot_row * std::f32::consts::TAU).cos().abs())
        * (0.075 * slot_strength)
        * (1.0 - 0.45 * raster.col_max)
}

fn eval_crt_slot_or_damper(raster: CrtRasterCoords, scene: &PhotoSceneContext) -> f32 {
    let uses_slot_mask = match scene.crt_filter {
        CrtFilter::Lottes => true,
        CrtFilter::Halo => (scene.halo.slotmask + scene.halo.slotmask1) > 0.01,
        CrtFilter::Beam => scene.beam.shadow_mask > 0.0 && scene.beam.slot_mask > 0.01,
        CrtFilter::Off => false,
    };
    if uses_slot_mask {
        return eval_crt_slot_bridge(raster, scene);
    }
    let active_shadow_mask = match scene.crt_filter {
        CrtFilter::Halo => scene.halo.shadow_mask,
        CrtFilter::Beam => scene.beam.shadow_mask,
        _ => 0.0,
    };
    if active_shadow_mask >= 5.0 {
        return 1.0
            - ((-0.5 * ((raster.sv - 0.30) / 0.0010).powi(2)).exp()
                + (-0.5 * ((raster.sv - 0.70) / 0.0010).powi(2)).exp())
                * 0.03;
    }
    1.0
}

fn crt_mask_weight(scene: &PhotoSceneContext) -> f32 {
    match scene.crt_filter {
        CrtFilter::Halo => (scene.halo.maskstr / 0.42).clamp(0.4, 1.5),
        CrtFilter::Beam if scene.beam.shadow_mask <= 0.0 || scene.beam.mask_strength <= 0.001 => {
            0.0
        }
        CrtFilter::Beam => (scene.beam.mask_strength / 0.36).clamp(0.0, 1.5),
        _ => 1.0,
    }
}

fn eval_crt_phosphor_mask(
    sample: CrtMaskSample,
    dims: ImageDims,
    scene: &PhotoSceneContext,
) -> [f32; 3] {
    let mask_scale = match scene.crt_filter {
        CrtFilter::Halo => scene.halo.masksize.clamp(1.0, 4.0),
        CrtFilter::Beam => scene.beam.mask_size.clamp(1.0, 4.0),
        _ => 1.0,
    };
    let triad_count = if dims.width.max(dims.height) >= 320 {
        640.0f32 / mask_scale
    } else {
        (dims.width as f32 * 0.45 / mask_scale).clamp(24.0, 80.0)
    };
    let triad_x = sample.curved_uv.u * triad_count;
    let theta = triad_x * std::f32::consts::TAU;
    let mask_str = 0.038 * crt_mask_weight(scene) * (1.0 - 0.45 * sample.col_max * sample.col_max);
    let mod_factor = eval_crt_slot_or_damper(
        CrtRasterCoords {
            sv: sample.curved_uv.v,
            triad_x,
            scan_coord: sample.scan_coord,
            col_max: sample.col_max,
        },
        scene,
    );
    [
        (1.0 + mask_str * theta.cos()) * mod_factor,
        (1.0 + mask_str * (theta - 2.0943951).cos()) * mod_factor,
        (1.0 + mask_str * (theta - 4.1887902).cos()) * mod_factor,
    ]
}

fn apply_crt_halation_bloom(
    col: [f32; 3],
    ambient_edge: [f32; 3],
    beam: f32,
    scene: &PhotoSceneContext,
) -> [f32; 3] {
    let halo_bloom_scale = match scene.crt_filter {
        CrtFilter::Halo => ((scene.halo.glow + scene.halo.bloom + scene.halo.halation * 2.0)
            / 1.20)
            .clamp(0.45, 1.65),
        CrtFilter::Beam => (scene.beam.halation * 2.5).clamp(0.0, 1.20),
        _ => 1.0,
    };
    let bloom_weight =
        (if scene.dark_room { 0.32 } else { 0.15 }) * halo_bloom_scale * (0.75 + 0.25 * beam);
    let amb_lum = luma(ambient_edge);
    let scale = (amb_lum * 0.65 + 0.15) * bloom_weight;
    std::array::from_fn(|c| col[c] + ambient_edge[c] * scale)
}

fn apply_crt_rolling_shutter(col: [f32; 3], uv: Uv, params: &PhotoCameraParams) -> [f32; 3] {
    let band_dist = ((uv.v - params.shutter_band_y) + (uv.u - 0.5) * 0.06).abs();
    let refresh_boost = (-0.5 * (band_dist / 0.18).powi(2)).exp();
    let shutter_mult = 1.0 + params.shutter_band_strength * (refresh_boost * 1.4 - 0.45);
    [
        col[0] * shutter_mult * 0.98,
        col[1] * shutter_mult,
        col[2] * shutter_mult * (1.0 + 0.04 * refresh_boost),
    ]
}

fn apply_lcd_bloom_and_ips_glow(
    col: [f32; 3],
    uv: Uv,
    ambient_edge: [f32; 3],
    cfg: LcdGlowConfig,
) -> ([f32; 3], f32) {
    let bloom_weight = if cfg.dark_room { 0.30 } else { 0.15 };
    let amb_lum = luma(ambient_edge);
    let bloom_scale = (amb_lum * 0.60 + 0.12) * bloom_weight;
    let bloomed = std::array::from_fn(|c| col[c] + ambient_edge[c] * bloom_scale);

    let corner_x = (uv.u - 0.5).abs() * 2.0;
    let corner_y = (uv.v - 0.5).abs() * 2.0;
    let ips_corner = (corner_x * corner_y).powf(1.6);
    let backlight_floor = if cfg.dark_room { 0.018 } else { 0.024 };
    let ips_glow = backlight_floor + 0.032 * ips_corner * cfg.view_angle_mag;
    let lum = luma(bloomed);
    let dark_mask = (1.0 - lum).powi(2);
    let out = [
        bloomed[0] + ips_glow * 0.88 * dark_mask,
        bloomed[1] + ips_glow * 0.94 * dark_mask,
        bloomed[2] + ips_glow * 1.12 * dark_mask,
    ];
    (out, lum)
}

fn eval_crt_room_ceiling_glow(ray: ReflectionRay) -> f32 {
    let troffer1 = eval_ceiling_troffer(
        CeilingTrofferSpec {
            center_x: -0.22,
            center_y: 0.42,
            half_len: 0.34,
            tube_sep: 0.046,
            gloss: 0.62,
        },
        ray,
    );
    let troffer2 = eval_ceiling_troffer(
        CeilingTrofferSpec {
            center_x: 0.20,
            center_y: 0.58,
            half_len: 0.25,
            tube_sep: 0.038,
            gloss: 0.62,
        },
        ray,
    ) * 0.35;
    let diffuse_room =
        (-0.5 * (((ray.ry - 0.40) / 0.26).powi(2) + ((ray.rx + 0.18) / 0.52).powi(2))).exp() * 0.09;
    (troffer1 + troffer2) * 0.32 + diffuse_room
}

/// Per-frame static rendering context for evaluating rays on the physical monitor plane.
struct MonitorPlaneCtx<'a> {
    source: RgbaView<'a>,
    ambient: &'a AmbientGrid,
    scene: &'a PhotoSceneContext,
    params: &'a PhotoCameraParams,
    trig: PrecomputedCameraTrig,
    atlas: RgbaView<'a>,
    silhouette: RgbaView<'a>,
}

impl<'a> MonitorPlaneCtx<'a> {
    /// Evaluates a single ray at monitor plane coordinate `hit.uv` (where `[0.0, 1.0]^2` is the
    /// active screen surface), combining screen pixels, CRT curvature/aperture or flat LCD panel,
    /// glass reflections, moiré interference, phosphor bloom, and surrounding physical monitor bezel.
    fn eval_point(&self, hit: RayHit) -> [f32; 3] {
        let ambient_edge = self.ambient.sample(Uv {
            u: hit.uv.u.clamp(0.02, 0.98),
            v: hit.uv.v.clamp(0.02, 0.98),
        });
        if self.scene.crt_filter != CrtFilter::Off {
            self.eval_crt_point(hit, ambient_edge)
        } else {
            self.eval_lcd_point(hit, ambient_edge)
        }
    }

    fn eval_crt_point(&self, hit: RayHit, ambient_edge: [f32; 3]) -> [f32; 3] {
        let tube = eval_crt_tube_hit(hit.uv, self.scene);
        if tube.aperture.dist >= 0.0 {
            let bezel = BezelSample {
                uv: tube.curved_uv,
                aperture: tube.aperture,
                ambient_edge,
                dark_room: self.scene.dark_room,
            };
            return eval_crt_bezel_and_room(&bezel, self.atlas);
        }

        let mut col = sample_rgb_bilinear(self.source, hit.uv);
        if !self.scene.retro_pc_frame_already_drawn && !self.scene.dark_room {
            col = apply_bezel_overhang_shadow(col, tube.aperture, CRT_OVERHANG_SHADOW);
        }
        let (col, beam) = self.apply_crt_raster_and_bloom(col, &tube, ambient_edge);
        let col = apply_crt_rolling_shutter(col, hit.uv, self.params);
        let col = self.apply_crt_moire(col, &tube, hit.sensor);
        let glass = CrtGlassInput { ambient_edge, beam };
        self.apply_crt_glass_reflections(col, &tube, hit.uv, glass)
    }

    fn apply_crt_raster_and_bloom(
        &self,
        col: [f32; 3],
        tube: &CrtTubeHit,
        ambient_edge: [f32; 3],
    ) -> ([f32; 3], f32) {
        let col_max = col[0].max(col[1]).max(col[2]).clamp(0.0, 1.0);
        let scan = eval_crt_scanline(tube.curved_uv.v, col_max, self.source.dims, self.scene);
        let mask = eval_crt_phosphor_mask(
            CrtMaskSample {
                curved_uv: tube.curved_uv,
                scan_coord: scan.scan_coord,
                col_max,
            },
            self.source.dims,
            self.scene,
        );
        let rastered = std::array::from_fn(|c| col[c] * scan.scan_mult * mask[c]);
        let bloomed = apply_crt_halation_bloom(rastered, ambient_edge, scan.beam, self.scene);
        (bloomed, scan.beam)
    }

    fn apply_crt_moire(&self, col: [f32; 3], tube: &CrtTubeHit, sensor: SensorCoord) -> [f32; 3] {
        let mx = sensor.nx * self.trig.cos_m - sensor.ny * self.trig.sin_m;
        let my = sensor.nx * self.trig.sin_m + sensor.ny * self.trig.cos_m;
        let sensor_v = my * 0.5 + 0.5;
        let scanline_beat = ((tube.curved_uv.v - sensor_v * 0.94) * self.params.moire_freq * 2.1
            + (tube.pos_x * tube.pos_x - tube.pos_y * tube.pos_y * 0.35) * 7.5)
            .sin();
        let shadow_beat = (mx * self.params.moire_freq * 0.85
            + (tube.pos_x * tube.pos_x + tube.pos_y * tube.pos_y) * 8.0)
            .sin()
            * (my * self.params.moire_freq * 0.35).cos();
        let lum = luma(col);
        let moire_mod = self.params.moire_strength * (0.35 + 0.65 * lum);
        let luma_ripple = 1.0 + scanline_beat * moire_mod * 1.15;
        [
            col[0] * luma_ripple * (1.0 + shadow_beat * moire_mod * 0.75),
            col[1] * luma_ripple * (1.0 - shadow_beat * moire_mod * 0.50),
            col[2] * luma_ripple * (1.0 + (shadow_beat * 1.7 + 1.1).sin() * moire_mod * 0.65),
        ]
    }

    fn apply_crt_glass_reflections(
        &self,
        col: [f32; 3],
        tube: &CrtTubeHit,
        hit_uv: Uv,
        glass: CrtGlassInput,
    ) -> [f32; 3] {
        let glass_scale = if self.scene.crt_glass_already_drawn {
            0.35
        } else {
            1.0
        };
        let glass_curve = if tube.has_warp { 1.0 } else { 0.22 };
        let geom = CrtGlassGeom {
            pos_x: tube.pos_x,
            pos_y: tube.pos_y,
            glass_scale,
            nx_glass: tube.pos_x * 0.24 * glass_curve,
            ny_glass: tube.pos_y * 0.28 * glass_curve,
            fresnel: (tube.pos_x.hypot(tube.pos_y) * 0.65)
                .clamp(0.0, 1.0)
                .powi(3)
                * if tube.has_warp { 0.14 } else { 0.06 },
        };
        if self.scene.dark_room {
            let rim = geom.fresnel * 0.25 * (luma(glass.ambient_edge) + 0.12) * geom.glass_scale;
            [
                col[0] + rim * 0.90,
                col[1] + rim * 0.95,
                col[2] + rim * 1.05,
            ]
        } else {
            self.apply_crt_light_room_glass(col, &geom, hit_uv, glass.beam)
        }
    }

    fn apply_crt_light_room_glass(
        &self,
        col: [f32; 3],
        geom: &CrtGlassGeom,
        hit_uv: Uv,
        beam: f32,
    ) -> [f32; 3] {
        let ray = ReflectionRay {
            rx: 2.0 * geom.nx_glass + self.params.light_offset[0],
            ry: -2.0 * geom.ny_glass + self.params.light_offset[1],
        };
        let ceiling_glow = eval_crt_room_ceiling_glow(ray);
        let sil_uv = Uv {
            u: (hit_uv.u + geom.nx_glass * 0.04 + self.params.pan_x * 0.5).clamp(0.0, 1.0),
            v: (hit_uv.v + geom.ny_glass * 0.04 + self.params.pan_y * 0.5).clamp(0.0, 1.0),
        };
        let sil_mask = sample_rgb_bilinear(self.silhouette, sil_uv)[0] * 0.78;
        let room_refl = (ceiling_glow + geom.fresnel * 0.50)
            * (1.0 - 0.72 * sil_mask)
            * geom.glass_scale
            * (0.72 + 0.28 * beam);
        let black_lift = 0.024 * (1.0 - 0.48 * sil_mask) * geom.glass_scale * (0.42 + 0.58 * beam);
        let atten = 1.0 - 0.18 * sil_mask * geom.glass_scale;
        let lit = [
            col[0] * atten + black_lift + room_refl * 0.90,
            col[1] * atten + black_lift + room_refl * 0.95,
            col[2] * atten + black_lift * 1.05 + room_refl * 1.04,
        ];
        self.apply_crt_flash_glare(lit, geom)
    }

    fn apply_crt_flash_glare(&self, col: [f32; 3], geom: &CrtGlassGeom) -> [f32; 3] {
        if !self.params.flash_active {
            return col;
        }
        let fdx = (geom.pos_x - self.params.flash_pos[0]) * 1.25;
        let fdy = geom.pos_y - self.params.flash_pos[1];
        let fdist = fdx.hypot(fdy);
        let flash_glare = ((-0.5 * (fdist / 0.15).powi(2)).exp() * 0.42
            + (-0.5 * (fdist / 0.42).powi(2)).exp() * 0.22)
            * self.params.flash_intensity
            * geom.glass_scale;
        [
            col[0] + flash_glare * 1.00,
            col[1] + flash_glare * 0.89,
            col[2] + flash_glare * 0.74,
        ]
    }

    fn eval_lcd_point(&self, hit: RayHit, ambient_edge: [f32; 3]) -> [f32; 3] {
        let aperture = eval_rounded_rect_aperture(hit.uv, 0.0045);
        if aperture.dist >= 0.0 {
            let bezel = BezelSample {
                uv: hit.uv,
                aperture,
                ambient_edge,
                dark_room: self.scene.dark_room,
            };
            return eval_flat_lcd_bezel(&bezel, self.atlas);
        }

        let mut col = sample_rgb_bilinear(self.source, hit.uv);
        if !self.scene.dark_room {
            col = apply_bezel_overhang_shadow(col, aperture, LCD_OVERHANG_SHADOW);
        }
        let (col, lum) = apply_lcd_bloom_and_ips_glow(
            col,
            hit.uv,
            ambient_edge,
            LcdGlowConfig {
                dark_room: self.scene.dark_room,
                view_angle_mag: self.trig.view_angle_mag,
            },
        );
        let col = self.apply_lcd_moire(col, hit, lum);
        if self.scene.dark_room {
            col
        } else {
            self.apply_lcd_ag_reflection(col, hit.uv)
        }
    }

    fn apply_lcd_moire(&self, col: [f32; 3], hit: RayHit, lum: f32) -> [f32; 3] {
        let mx = hit.sensor.nx * self.trig.cos_m - hit.sensor.ny * self.trig.sin_m;
        let my = hit.sensor.nx * self.trig.sin_m + hit.sensor.ny * self.trig.cos_m;
        let persp_delta_x = (hit.uv.u - 0.5) * 2.0 - mx;
        let persp_delta_y = (hit.uv.v - 0.5) * 2.0 - my;
        let moire_x =
            (mx * self.params.moire_freq + persp_delta_x * self.params.moire_freq * 0.42).sin();
        let moire_y = (my * self.params.moire_freq * 0.85
            + persp_delta_y * self.params.moire_freq * 0.36)
            .cos();
        let beat_phase = moire_x * moire_y;
        let moire_mod = self.params.moire_strength * (0.32 + 0.68 * lum);
        [
            col[0] * (1.0 + beat_phase * moire_mod),
            col[1] * (1.0 - beat_phase * moire_mod * 0.60),
            col[2] * (1.0 + (beat_phase * 1.6 + 0.9).sin() * moire_mod * 0.80),
        ]
    }

    fn apply_lcd_ag_reflection(&self, col: [f32; 3], uv: Uv) -> [f32; 3] {
        let pos_x = uv.u * 2.0 - 1.0;
        let pos_y = uv.v * 2.0 - 1.0;
        let ray = ReflectionRay {
            rx: pos_x * 0.18 + self.params.light_offset[0],
            ry: -pos_y * 0.18 + self.params.light_offset[1],
        };
        let ag_troffer = eval_ceiling_troffer(
            CeilingTrofferSpec {
                center_x: -0.20,
                center_y: 0.38,
                half_len: 0.42,
                tube_sep: 0.065,
                gloss: 0.22,
            },
            ray,
        ) * 0.18;
        let ag_ambient =
            (-0.5 * (((ray.ry - 0.32) / 0.38).powi(2) + ((ray.rx + 0.15) / 0.62).powi(2))).exp()
                * 0.055;
        let sil_uv = Uv {
            u: (uv.u + pos_x * 0.015 + self.params.pan_x * 0.5).clamp(0.0, 1.0),
            v: (uv.v + pos_y * 0.015 + self.params.pan_y * 0.5).clamp(0.0, 1.0),
        };
        let sil_mask = sample_rgb_bilinear(self.silhouette, sil_uv)[0] * 0.65;
        let room_refl = (ag_troffer + ag_ambient) * (1.0 - 0.68 * sil_mask);
        let black_lift = 0.018 * (1.0 - 0.42 * sil_mask);
        let atten = 1.0 - 0.10 * sil_mask;
        [
            col[0] * atten + black_lift + room_refl * 0.92,
            col[1] * atten + black_lift + room_refl * 0.96,
            col[2] * atten + black_lift * 1.04 + room_refl * 1.04,
        ]
    }
}

/// Computes target smartphone sensor output dimensions (upscaling real captures to 1920..=2400
/// on the longest side while preserving exact dimensions for small synthetic buffers `< 320px`).
fn compute_phone_photo_output_dims(source: ImageDims) -> ImageDims {
    let longest = source.width.max(source.height);
    if longest < 320 {
        return ImageDims {
            width: source.width.max(1),
            height: source.height.max(1),
        };
    }
    let target_long = longest.clamp(1920, 2400);
    if source.width >= source.height {
        let height = ((source.height as u64 * target_long as u64) / source.width.max(1) as u64)
            .max(1) as u32;
        ImageDims {
            width: target_long,
            height,
        }
    } else {
        let width = ((source.width as u64 * target_long as u64) / source.height.max(1) as u64)
            .max(1) as u32;
        ImageDims {
            width,
            height: target_long,
        }
    }
}

fn render_monitor_scene_pass(
    ctx: &MonitorPlaneCtx<'_>,
    out_dims: ImageDims,
    aspect: f32,
) -> Vec<[f32; 3]> {
    let out_w = out_dims.width as usize;
    let out_h = out_dims.height as usize;
    let inv_out_w_2 = 2.0 / (out_dims.width as f32);
    let inv_out_h_2 = 2.0 / (out_dims.height as f32);
    let mut scene_buf = vec![[0.0f32; 3]; out_w * out_h];
    for y in 0..out_dims.height {
        let ny = (y as f32 + 0.5) * inv_out_h_2 - 1.0;
        let row_base = (y as usize) * out_w;
        for x in 0..out_dims.width {
            let nx = (x as f32 + 0.5) * inv_out_w_2 - 1.0;
            let sensor = SensorCoord { nx, ny };
            let uv = ctx.trig.project_uv(ctx.params, sensor, aspect);
            scene_buf[row_base + x as usize] = ctx.eval_point(RayHit { uv, sensor });
        }
    }
    scene_buf
}

#[inline]
fn isp_tone_curve(v: f32) -> f32 {
    let c = v.max(0.0);
    let mapped = (c * (1.06 + 0.22 * c)) / (1.0 + 0.26 * c * c);
    let s = mapped.clamp(0.0, 1.0);
    s * s * (3.0 - 2.0 * s) * 0.22 + s * 0.78
}

/// Pass 2 smartphone sensor post-processor: center-weighted OIS micro-tremor blur,
/// lateral corner chromatic aberration, ISP tone curve, vignetting, and high-ISO grain.
struct SensorPostProcess<'a> {
    scene_buf: &'a [[f32; 3]],
    dims: ImageDims,
    params: &'a PhotoCameraParams,
    base_taps: [(f32, f32, f32); 3],
    seed_offset: f32,
    exp_wb: [f32; 3],
    ca_scale: f32,
}

impl<'a> SensorPostProcess<'a> {
    fn new(scene_buf: &'a [[f32; 3]], dims: ImageDims, params: &'a PhotoCameraParams) -> Self {
        let shake_dx = params.shake_angle_rad.cos() * params.shake_px;
        let shake_dy = params.shake_angle_rad.sin() * params.shake_px;
        let tap_offsets: [(f32, f32, f32); 3] =
            [(-0.55, -0.35, 0.10), (0.0, 0.0, 0.78), (0.65, 0.45, 0.12)];
        let base_taps = tap_offsets.map(|(t_par, t_perp, wt)| {
            let perp_term = 0.15 * (t_perp * t_perp - 0.3);
            (
                shake_dx * t_par - shake_dy * perp_term,
                shake_dy * t_par + shake_dx * perp_term,
                wt,
            )
        });
        Self {
            scene_buf,
            dims,
            params,
            base_taps,
            seed_offset: ((params.seed & 0xFFFF) as f32) * 0.137,
            exp_wb: [
                params.exposure_gain * params.wb_rgb[0],
                params.exposure_gain * params.wb_rgb[1],
                params.exposure_gain * params.wb_rgb[2],
            ],
            ca_scale: params.chromatic_aberration * (dims.width as f32),
        }
    }

    #[inline]
    fn sample_channel(&self, pt: SamplePoint, ch: usize) -> f32 {
        let out_w = self.dims.width as usize;
        let max_ix = out_w - 1;
        let max_iy = (self.dims.height as usize) - 1;
        let cx = pt.x.clamp(0.0, max_ix as f32);
        let cy = pt.y.clamp(0.0, max_iy as f32);
        let x0 = cx as usize;
        let y0 = cy as usize;
        let x1 = (x0 + 1).min(max_ix);
        let y1 = (y0 + 1).min(max_iy);
        let tx = cx - x0 as f32;
        let ty = cy - y0 as f32;
        let row0 = y0 * out_w;
        let row1 = y1 * out_w;
        let c00 = self.scene_buf[row0 + x0][ch];
        let c10 = self.scene_buf[row0 + x1][ch];
        let c01 = self.scene_buf[row1 + x0][ch];
        let c11 = self.scene_buf[row1 + x1][ch];
        (c00 + (c10 - c00) * tx) * (1.0 - ty) + (c01 + (c11 - c01) * tx) * ty
    }

    #[inline]
    fn sample_tremor_ca(&self, px: SamplePoint, sensor: SensorCoord, r2: f32) -> [f32; 3] {
        let ca_px = self.ca_scale * r2;
        let ca_x = sensor.nx * ca_px;
        let ca_y = sensor.ny * ca_px;
        let corner_blur = 1.0 + self.params.defocus_strength * r2 * 0.35;
        self.base_taps
            .iter()
            .fold([0.0f32; 3], |acc, &(bx, by, wt)| {
                let gx = px.x + bx * corner_blur;
                let gy = px.y + by * corner_blur;
                [
                    acc[0]
                        + self.sample_channel(
                            SamplePoint {
                                x: gx + ca_x,
                                y: gy + ca_y,
                            },
                            0,
                        ) * wt,
                    acc[1] + self.sample_channel(SamplePoint { x: gx, y: gy }, 1) * wt,
                    acc[2]
                        + self.sample_channel(
                            SamplePoint {
                                x: gx - ca_x,
                                y: gy - ca_y,
                            },
                            2,
                        ) * wt,
                ]
            })
    }

    #[inline]
    fn apply_isp_and_grain(&self, acc: [f32; 3], px: SamplePoint, r2: f32) -> [u8; 3] {
        let vig = (1.0 - self.params.vignette_strength * r2 * 0.50).clamp(0.65, 1.0);
        let r = isp_tone_curve(acc[0] * self.exp_wb[0]) * vig;
        let g = isp_tone_curve(acc[1] * self.exp_wb[1]) * vig;
        let b = isp_tone_curve(acc[2] * self.exp_wb[2]) * vig;

        let lum = luma([r, g, b]);
        let shadow_noise_boost = 1.25 - 0.55 * lum.clamp(0.0, 1.0);
        let luma_grain = (hash21(SamplePoint {
            x: px.x + self.seed_offset,
            y: px.y + self.seed_offset * 1.7,
        }) - 0.5)
            * 2.0
            * self.params.iso_noise_lum
            * shadow_noise_boost;
        let cb_grain = (value_noise(SamplePoint {
            x: px.x * 0.75 + self.seed_offset,
            y: px.y * 0.75,
        }) - 0.5)
            * 2.0
            * self.params.iso_noise_chroma
            * shadow_noise_boost;
        let cr_grain = (value_noise(SamplePoint {
            x: px.x * 0.75 + 91.7,
            y: px.y * 0.75 + self.seed_offset,
        }) - 0.5)
            * 2.0
            * self.params.iso_noise_chroma
            * shadow_noise_boost;

        let rf = (r + luma_grain + cr_grain).clamp(0.0, 1.0);
        let gf = (g + luma_grain - 0.35 * cb_grain - 0.45 * cr_grain).clamp(0.0, 1.0);
        let bf = (b + luma_grain + cb_grain).clamp(0.0, 1.0);
        [
            (rf * 255.0).round() as u8,
            (gf * 255.0).round() as u8,
            (bf * 255.0).round() as u8,
        ]
    }

    fn eval_pixel(&self, coord: PixelCoord, inv_dims_2: [f32; 2]) -> [u8; 3] {
        let px = SamplePoint {
            x: coord.x as f32,
            y: coord.y as f32,
        };
        let sensor = SensorCoord {
            nx: (px.x + 0.5) * inv_dims_2[0] - 1.0,
            ny: (px.y + 0.5) * inv_dims_2[1] - 1.0,
        };
        let r2 = sensor.nx * sensor.nx + sensor.ny * sensor.ny;
        let acc = self.sample_tremor_ca(px, sensor, r2);
        self.apply_isp_and_grain(acc, px, r2)
    }

    fn render_output(&self, format: PhotoPixelFormat) -> Vec<u8> {
        let out_w = self.dims.width as usize;
        let out_h = self.dims.height as usize;
        let stride = match format {
            PhotoPixelFormat::Rgb8 => 3usize,
            PhotoPixelFormat::Rgba8 => 4usize,
        };
        let inv_dims_2 = [
            2.0 / (self.dims.width as f32),
            2.0 / (self.dims.height as f32),
        ];
        let mut out_bytes = vec![0u8; out_w * out_h * stride];
        for y in 0..self.dims.height {
            let row_base = (y as usize) * out_w;
            for x in 0..self.dims.width {
                let rgb = self.eval_pixel(PixelCoord { x, y }, inv_dims_2);
                let out_idx = (row_base + x as usize) * stride;
                out_bytes[out_idx] = rgb[0];
                out_bytes[out_idx + 1] = rgb[1];
                out_bytes[out_idx + 2] = rgb[2];
                if format == PhotoPixelFormat::Rgba8 {
                    out_bytes[out_idx + 3] = 255;
                }
            }
        }
        out_bytes
    }
}

fn render_phone_photo_inner(
    source: RgbaView<'_>,
    scene: &PhotoSceneContext,
    params: &PhotoCameraParams,
    format: PhotoPixelFormat,
) -> (Vec<u8>, u32, u32) {
    let out_dims = compute_phone_photo_output_dims(source.dims);
    let aspect = (out_dims.width as f32) / (out_dims.height as f32);
    let trig = PrecomputedCameraTrig::new(params, aspect);
    let ambient = AmbientGrid::build(
        source,
        ImageDims {
            width: 64,
            height: 48,
        },
    );
    let plane_ctx = MonitorPlaneCtx {
        source,
        ambient: &ambient,
        scene,
        params,
        trig,
        atlas: RgbaView::from_image(bezel_atlas()),
        silhouette: RgbaView::from_image(silhouette_mask()),
    };

    let scene_buf = render_monitor_scene_pass(&plane_ctx, out_dims, aspect);
    let post = SensorPostProcess::new(&scene_buf, out_dims, params);
    let out_bytes = post.render_output(format);
    (out_bytes, out_dims.width, out_dims.height)
}

/// Renders the complete smartphone photo of the monitor into an RGBA8 buffer `(pixels, out_w, out_h)`.
pub fn render_phone_photo_rgba(
    pixels: &[u8],
    dims: ImageDims,
    scene: &PhotoSceneContext,
    params: &PhotoCameraParams,
) -> (Vec<u8>, u32, u32) {
    render_phone_photo_inner(
        RgbaView { pixels, dims },
        scene,
        params,
        PhotoPixelFormat::Rgba8,
    )
}

/// Renders the complete smartphone photo of the monitor directly into a packed RGB8 buffer
/// `(rgb_pixels, out_w, out_h)`, avoiding an intermediate RGBA8 allocation and alpha-strip copy.
pub fn render_phone_photo_rgb(
    pixels: &[u8],
    dims: ImageDims,
    scene: &PhotoSceneContext,
    params: &PhotoCameraParams,
) -> (Vec<u8>, u32, u32) {
    render_phone_photo_inner(
        RgbaView { pixels, dims },
        scene,
        params,
        PhotoPixelFormat::Rgb8,
    )
}

/// Synthesizes a smartphone photo of the monitor (`Ctrl+S`) and encodes it as a JPEG image
/// with realistic phone compression quality.
pub fn encode_phone_photo_jpeg(
    pixels: &[u8],
    dims: ImageDims,
    scene: &PhotoSceneContext,
    params: &PhotoCameraParams,
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        dims.width > 0 && dims.height > 0,
        "Invalid screenshot dimensions"
    );
    anyhow::ensure!(
        pixels.len() == (dims.width as usize) * (dims.height as usize) * 4,
        "Unexpected RGBA pixel buffer length"
    );

    let (rgb, out_w, out_h) = render_phone_photo_rgb(pixels, dims, scene, params);

    let mut jpeg_bytes = Vec::with_capacity((out_w * out_h) as usize / 2);
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, params.jpeg_quality);
    encoder.encode(&rgb, out_w, out_h, ColorType::Rgb8.into())?;
    Ok(jpeg_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn test_screenshot_hotkeys_s_and_ctrl_s() {
        let ctx = egui::Context::default();

        // 1. Plain `S` triggers Normal screenshot and consumes the key event
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::S,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(input, |ctx| {
            assert_eq!(check_screenshot_hotkeys(ctx), Some(ScreenshotMode::Normal));
            assert_eq!(check_screenshot_hotkeys(ctx), None);
        });

        // Release `S` before next key-down so egui does not mark the next press as `repeat: true`
        let mut release_input = egui::RawInput::default();
        release_input.events.push(egui::Event::Key {
            key: egui::Key::S,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(release_input, |_| {});

        // 2. `Ctrl+S` triggers PhonePhoto screenshot (and does NOT fall through to Normal)
        let mut input = egui::RawInput {
            modifiers: egui::Modifiers::CTRL,
            ..Default::default()
        };
        input.events.push(egui::Event::Key {
            key: egui::Key::S,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        });
        let _ = ctx.run(input, |ctx| {
            assert_eq!(
                check_screenshot_hotkeys(ctx),
                Some(ScreenshotMode::PhonePhoto)
            );
            assert_eq!(check_screenshot_hotkeys(ctx), None);
        });

        let mut release_input = egui::RawInput::default();
        release_input.events.push(egui::Event::Key {
            key: egui::Key::S,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(release_input, |_| {});

        // 3. `Shift+S` or `Alt+S` does not trigger either mode
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::S,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        });
        let _ = ctx.run(input, |ctx| {
            assert_eq!(check_screenshot_hotkeys(ctx), None);
        });
    }

    #[test]
    fn test_encode_normal_jpeg_roundtrip() {
        let dims = ImageDims {
            width: 32,
            height: 24,
        };
        let mut pixels = vec![0u8; (dims.width * dims.height * 4) as usize];
        for (i, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i % 255) as u8;
            px[1] = ((i * 3) % 255) as u8;
            px[2] = ((i * 7) % 255) as u8;
            px[3] = 255;
        }
        let jpg = encode_normal_jpeg(&pixels, dims).unwrap();
        let decoded = image::load_from_memory(&jpg).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (dims.width, dims.height));
    }

    #[test]
    fn test_phone_camera_params_viewability_and_framing_bounds() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let scene = PhotoSceneContext {
            crt_filter: CrtFilter::Lottes,
            dark_room: false,
            ..Default::default()
        };

        for _ in 0..100 {
            let params = PhotoCameraParams::random(&mut rng, &scene);
            assert!(
                params.roll_rad.abs() >= 0.8f32.to_radians(),
                "Photo should always have noticeable hand-held rotation"
            );

            // Sample a 50x50 grid across the photo frame and measure what fraction of the
            // photo shows the monitor screen vs surrounding bezel/toolbar, and how much of
            // the screen is retained inside the photo.
            let grid_n = 50;
            let mut photo_screen_pixels = 0usize;
            let mut min_u = 1.0f32;
            let mut max_u = 0.0f32;
            let mut min_v = 1.0f32;
            let mut max_v = 0.0f32;

            for gy in 0..grid_n {
                let ny = (gy as f32 + 0.5) / (grid_n as f32) * 2.0 - 1.0;
                for gx in 0..grid_n {
                    let nx = (gx as f32 + 0.5) / (grid_n as f32) * 2.0 - 1.0;
                    let Uv { u, v } =
                        params.project_photo_to_monitor_uv(SensorCoord { nx, ny }, 4.0 / 3.0);
                    if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
                        photo_screen_pixels += 1;
                    }
                    // Ensure we never project far outside the bezel into a room/wall area
                    assert!(
                        (-0.115..=1.115).contains(&u) && (-0.115..=1.115).contains(&v),
                        "Projected UV ({u:.3}, {v:.3}) went too far outside the monitor bezel"
                    );
                    min_u = min_u.min(u);
                    max_u = max_u.max(u);
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
            }

            let total_samples = (grid_n * grid_n) as f32;
            let bezel_fraction = 1.0 - (photo_screen_pixels as f32 / total_samples);
            assert!(
                (0.025..=0.22).contains(&bezel_fraction),
                "Expected surrounding bezel/toolbar to occupy 2.5%..22% of photo frame, got {:.1}%",
                bezel_fraction * 100.0
            );

            // Verify that the vast majority of the screen is covered inside the photo
            let covered_w = (max_u.min(1.0) - min_u.max(0.0)).clamp(0.0, 1.0);
            let covered_h = (max_v.min(1.0) - min_v.max(0.0)).clamp(0.0, 1.0);
            assert!(
                covered_w * covered_h >= 0.88,
                "Expected at least 88% of the screen to remain in the picture, got {:.1}%",
                covered_w * covered_h * 100.0
            );
        }
    }

    #[test]
    fn test_phone_photo_randomization_and_room_modes() {
        let dims = ImageDims {
            width: 160,
            height: 120,
        };
        let mut pixels = vec![0u8; (dims.width * dims.height * 4) as usize];
        for px in pixels.as_chunks_mut::<4>().0 {
            *px = [60, 140, 210, 255];
        }

        let mut rng = rand::rngs::StdRng::seed_from_u64(12345);
        let crt_light_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Lottes,
            dark_room: false,
            ..Default::default()
        };
        let p1 = PhotoCameraParams::random(&mut rng, &crt_light_scene);
        let p2 = PhotoCameraParams::random(&mut rng, &crt_light_scene);

        let (img1, w1, h1) = render_phone_photo_rgba(&pixels, dims, &crt_light_scene, &p1);
        let (img2, w2, h2) = render_phone_photo_rgba(&pixels, dims, &crt_light_scene, &p2);
        assert_eq!((w1, h1), (dims.width, dims.height));
        assert_eq!((w2, h2), (dims.width, dims.height));
        assert_ne!(
            img1, img2,
            "Two randomized Ctrl+S photos must not be identical"
        );

        // Compare Light Room vs Dark Room with identical camera pose
        let crt_dark_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Lottes,
            dark_room: true,
            ..Default::default()
        };
        let mut fixed_params = p1.clone();
        fixed_params.exposure_gain = 1.0;
        let (light_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &crt_light_scene, &fixed_params);
        let (dark_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &crt_dark_scene, &fixed_params);
        assert_ne!(light_rgba, dark_rgba);

        // Compare CRT mode vs Flat LCD mode
        let lcd_light_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Off,
            dark_room: false,
            ..Default::default()
        };
        let lcd_params = PhotoCameraParams::random(&mut rng, &lcd_light_scene);
        assert_eq!(
            lcd_params.barrel_k1, 0.0,
            "Flat LCD mode must have zero barrel curvature"
        );
        assert_eq!(
            lcd_params.shutter_band_strength, 0.0,
            "Flat LCD mode must not have CRT rolling-shutter band"
        );
        assert!(
            !lcd_params.flash_active,
            "Flat LCD mode must not have CRT curved glass flash glare"
        );
        let (lcd_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &lcd_light_scene, &fixed_params);
        assert_ne!(light_rgba, lcd_rgba);

        // Verify that a 640x480 window capture upscales to 1920x1440 (2015-smartphone resolution)
        let win_dims = ImageDims {
            width: 640,
            height: 480,
        };
        let win_pixels = vec![120u8; (win_dims.width * win_dims.height * 4) as usize];
        let (_, hi_w, hi_h) =
            render_phone_photo_rgba(&win_pixels, win_dims, &lcd_light_scene, &lcd_params);
        assert_eq!((hi_w, hi_h), (1920, 1440));

        // Verify JPEG encoding produces valid decodable JPEG
        let jpeg = encode_phone_photo_jpeg(&pixels, dims, &crt_light_scene, &p1).unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!(decoded.width(), dims.width);
        assert_eq!(decoded.height(), dims.height);
    }

    #[test]
    fn test_crt_phone_photo_renders_visible_scanlines() {
        let dims = ImageDims {
            width: 160,
            height: 120,
        };
        let pixels = vec![190u8; (dims.width * dims.height * 4) as usize];
        let mut rng = rand::rngs::StdRng::seed_from_u64(777);

        for (filter, dark_room) in [
            (CrtFilter::Lottes, false),
            (CrtFilter::Lottes, true),
            (CrtFilter::Halo, false),
            (CrtFilter::Halo, true),
            (CrtFilter::Beam, false),
            (CrtFilter::Beam, true),
        ] {
            let scene = PhotoSceneContext {
                crt_filter: filter,
                dark_room,
                ..Default::default()
            };
            let mut params = PhotoCameraParams::random(&mut rng, &scene);
            params.iso_noise_lum = 0.0;
            params.iso_noise_chroma = 0.0;

            let (rgba, out_w, out_h) = render_phone_photo_rgba(&pixels, dims, &scene, &params);

            // Inspect a vertical slice down the center of the screen (`y` in 25%..75% of `out_h`)
            // and verify subtle, natural scanline peak-to-trough modulation is present without harsh dark bars.
            let cx = out_w / 2;
            let mut max_step_delta = 0.0f32;
            let mut direction_changes = 0usize;
            let mut prev_delta = 0.0f32;

            for y in (out_h / 4 + 1)..(out_h * 3 / 4) {
                let idx = ((y * out_w + cx) as usize) * 4;
                let lum = 0.2126 * (rgba[idx] as f32)
                    + 0.7152 * (rgba[idx + 1] as f32)
                    + 0.0722 * (rgba[idx + 2] as f32);
                let prev_idx = (((y - 1) * out_w + cx) as usize) * 4;
                let prev_lum = 0.2126 * (rgba[prev_idx] as f32)
                    + 0.7152 * (rgba[prev_idx + 1] as f32)
                    + 0.0722 * (rgba[prev_idx + 2] as f32);
                let delta = lum - prev_lum;
                max_step_delta = max_step_delta.max(delta.abs());
                if delta.abs() > 0.8 {
                    if (delta > 0.0 && prev_delta < 0.0) || (delta < 0.0 && prev_delta > 0.0) {
                        direction_changes += 1;
                    }
                    prev_delta = delta;
                }
            }

            assert!(
                (3.0..=28.0).contains(&max_step_delta),
                "Expected subtle, natural adjacent-scanline contrast (3..28 luma levels), got {max_step_delta:.1} for {filter:?} dark_room={dark_room}",
            );
            assert!(
                direction_changes >= 18,
                "Expected fine alternating horizontal scanline peaks and troughs, got {direction_changes} reversals for {filter:?} dark_room={dark_room}"
            );
        }
    }

    #[test]
    fn test_screenshot_state_and_clipboard_publish() {
        let mut state = ScreenshotState::default();
        let clipboard = Arc::new(Clipboard::default());
        let ctx = egui::Context::default();

        // 1. Queue Normal screenshot
        assert!(state.request(ScreenshotMode::Normal, PhotoSceneContext::default()));
        assert!(state.has_pending());
        assert_eq!(state.pending_mode(), Some(ScreenshotMode::Normal));
        // Duplicate request while pending is rejected
        assert!(!state.request(ScreenshotMode::PhonePhoto, PhotoSceneContext::default()));

        let handle = state.capture_handle();
        let req = handle.take_pending().expect("expected pending request");
        assert!(!state.has_pending());

        let dims = ImageDims {
            width: 32,
            height: 24,
        };
        let pixels = vec![180u8; (dims.width * dims.height * 4) as usize];

        // Verify RAM-backed clipboard temp-file publishing directly via publish_bytes_with
        let jpg_bytes = encode_normal_jpeg(&pixels, dims).unwrap();
        let published_len = clipboard
            .publish_bytes_with(
                &crate::replay::clipboard::FileTemplate {
                    prefix: "screenshot-".into(),
                    suffix: ".jpg".into(),
                },
                &jpg_bytes,
                |path| {
                    assert!(path.exists());
                    assert_eq!(path.extension().and_then(|s| s.to_str()), Some("jpg"));
                    Ok(None)
                },
            )
            .unwrap();
        assert_eq!(published_len, jpg_bytes.len());

        handle.save_to_clipboard(
            req,
            Some((pixels.clone(), dims.width, dims.height)),
            clipboard.clone(),
            ctx.clone(),
        );

        // Wait briefly for worker thread to complete (Copied if X11/Wayland active, or Failed if headless)
        let mut finished_normal = false;
        for _ in 0..100 {
            for ev in state.poll_events() {
                if matches!(
                    ev,
                    ScreenshotEvent::Copied(ScreenshotMode::Normal)
                        | ScreenshotEvent::Failed(ScreenshotMode::Normal, _)
                ) {
                    finished_normal = true;
                }
            }
            if finished_normal {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(finished_normal, "Expected Normal screenshot worker event");

        // 2. Queue PhonePhoto screenshot
        let scene = PhotoSceneContext {
            crt_filter: CrtFilter::Halo,
            dark_room: true,
            ..Default::default()
        };
        assert!(state.request(ScreenshotMode::PhonePhoto, scene));
        let req2 = handle
            .take_pending()
            .expect("expected pending PhonePhoto request");
        handle.save_to_clipboard(
            req2,
            Some((pixels, dims.width, dims.height)),
            clipboard,
            ctx,
        );

        let mut finished_phone = false;
        for _ in 0..100 {
            for ev in state.poll_events() {
                if matches!(
                    ev,
                    ScreenshotEvent::Copied(ScreenshotMode::PhonePhoto)
                        | ScreenshotEvent::Failed(ScreenshotMode::PhonePhoto, _)
                ) {
                    finished_phone = true;
                }
            }
            if finished_phone {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            finished_phone,
            "Expected PhonePhoto screenshot worker event"
        );
    }

    #[test]
    fn test_halo_curvature_and_preset_settings_carry_over_to_phone_photo() {
        let dims = ImageDims {
            width: 160,
            height: 120,
        };
        let pixels = vec![200u8; (dims.width * dims.height * 4) as usize];
        let mut rng = rand::rngs::StdRng::seed_from_u64(999);

        let wega = crate::app::models::HaloSettings::preset_sony_trinitron_wega();
        let wega_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Halo,
            dark_room: false,
            warp: [0.0, 0.0],
            corner_size: wega.corner_size,
            halo: wega,
            ..Default::default()
        };

        let trinitron_90s = crate::app::models::HaloSettings::preset_sony_trinitron_90s();
        let curved_90s_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Halo,
            dark_room: false,
            warp: [0.031, 0.041],
            corner_size: trinitron_90s.corner_size,
            halo: trinitron_90s,
            ..Default::default()
        };

        let blackstripe = crate::app::models::HaloSettings::preset_toshiba_blackstripe_80s();
        let blackstripe_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Halo,
            dark_room: false,
            warp: [0.031, 0.041],
            corner_size: blackstripe.corner_size,
            halo: blackstripe,
            ..Default::default()
        };

        let wega_params = PhotoCameraParams::random(&mut rng, &wega_scene);
        assert_eq!(
            wega_params.barrel_k1, 0.0,
            "Flat-glass CRT (WEGA, curvature=false) must have zero barrel_k1"
        );
        let curved_params = PhotoCameraParams::random(&mut rng, &curved_90s_scene);
        assert!(
            curved_params.barrel_k1 > 0.0,
            "Curved CRT (90s Trinitron, curvature=true) must have positive barrel_k1"
        );

        // Render with identical camera pose to verify that curvature, corner_size, and slotmask
        // produce distinct output photos
        let (wega_rgba, _, _) = render_phone_photo_rgba(&pixels, dims, &wega_scene, &wega_params);
        let (curved_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &curved_90s_scene, &wega_params);
        let (blackstripe_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &blackstripe_scene, &wega_params);

        assert_ne!(
            wega_rgba, curved_rgba,
            "Flat WEGA vs Curved 90s Trinitron must render differently in Ctrl+S photo"
        );
        assert_ne!(
            curved_rgba, blackstripe_rgba,
            "90s Trinitron (Aperture Grille) vs 80s Toshiba Blackstripe (Slot Mask + deeper corners) must render differently"
        );
    }

    #[test]
    fn test_beam_curvature_and_preset_settings_carry_over_to_phone_photo() {
        let dims = ImageDims {
            width: 160,
            height: 120,
        };
        let pixels = vec![190u8; (dims.width * dims.height * 4) as usize];
        let mut rng = rand::rngs::StdRng::seed_from_u64(999);

        let mut wega_beam = crate::app::models::BeamSettings::default();
        wega_beam
            .apply_mask_preset(&crate::app::models::BeamMaskPreset::preset_sony_trinitron_wega());
        let wega_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Beam,
            dark_room: false,
            warp: [0.0, 0.0],
            corner_size: wega_beam.corner_size,
            beam: wega_beam,
            ..Default::default()
        };

        let mut curved_beam = crate::app::models::BeamSettings::default();
        curved_beam
            .apply_mask_preset(&crate::app::models::BeamMaskPreset::preset_sony_trinitron_90s());
        let curved_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Beam,
            dark_room: false,
            warp: [curved_beam.warp_x, curved_beam.warp_y],
            corner_size: curved_beam.corner_size,
            beam: curved_beam,
            ..Default::default()
        };

        let mut blackstripe_beam = crate::app::models::BeamSettings::default();
        blackstripe_beam.apply_mask_preset(
            &crate::app::models::BeamMaskPreset::preset_toshiba_blackstripe_80s(),
        );
        let blackstripe_scene = PhotoSceneContext {
            crt_filter: CrtFilter::Beam,
            dark_room: false,
            warp: [blackstripe_beam.warp_x, blackstripe_beam.warp_y],
            corner_size: blackstripe_beam.corner_size,
            beam: blackstripe_beam,
            ..Default::default()
        };

        let wega_params = PhotoCameraParams::random(&mut rng, &wega_scene);
        assert_eq!(
            wega_params.barrel_k1, 0.0,
            "Flat-glass Beam CRT (WEGA, curvature=false) must have zero barrel_k1"
        );
        let curved_params = PhotoCameraParams::random(&mut rng, &curved_scene);
        assert!(
            curved_params.barrel_k1 > 0.0,
            "Curved Beam CRT (90s Trinitron, curvature=true) must have positive barrel_k1"
        );

        let mut clean_params = wega_params.clone();
        clean_params.iso_noise_lum = 0.0;
        clean_params.iso_noise_chroma = 0.0;
        clean_params.exposure_gain = 1.0;

        let (wega_rgba, _, _) = render_phone_photo_rgba(&pixels, dims, &wega_scene, &clean_params);
        let (curved_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &curved_scene, &clean_params);
        let (blackstripe_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &blackstripe_scene, &clean_params);

        assert_ne!(
            wega_rgba, curved_rgba,
            "Flat WEGA vs Curved 90s Trinitron in Beam mode must render differently in Ctrl+S photo"
        );
        assert_ne!(
            curved_rgba, blackstripe_rgba,
            "90s Trinitron vs 80s Toshiba Blackstripe in Beam mode must render differently in Ctrl+S photo"
        );

        // Verify Beam mode does not suffer Halo's heavy additive sRGB bloom washout when halation = 0.0
        let mut zero_halo_scene = wega_scene.clone();
        zero_halo_scene.dark_room = true;
        zero_halo_scene.beam.halation = 0.0;
        let mut halo_washout_scene = zero_halo_scene.clone();
        halo_washout_scene.crt_filter = CrtFilter::Halo;

        let (beam_dark_rgba, out_w, out_h) =
            render_phone_photo_rgba(&pixels, dims, &zero_halo_scene, &clean_params);
        let (halo_dark_rgba, _, _) =
            render_phone_photo_rgba(&pixels, dims, &halo_washout_scene, &clean_params);

        let center_idx = (((out_h / 2) * out_w + (out_w / 2)) as usize) * 4;
        assert!(
            beam_dark_rgba[center_idx] < halo_dark_rgba[center_idx],
            "Beam dark-room photo with halation=0 ({}) should avoid Halo's additive sRGB bloom boost ({})",
            beam_dark_rgba[center_idx],
            halo_dark_rgba[center_idx]
        );
    }

    #[test]
    fn test_render_phone_photo_rgb_matches_rgba_channels_and_trig_projection() {
        let dims = ImageDims {
            width: 96,
            height: 72,
        };
        let mut pixels = vec![0u8; (dims.width * dims.height * 4) as usize];
        for (i, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = ((i * 5) % 251) as u8;
            px[1] = ((i * 11) % 251) as u8;
            px[2] = ((i * 17) % 251) as u8;
            px[3] = 255;
        }

        let mut rng = rand::rngs::StdRng::seed_from_u64(2026);
        let scene = PhotoSceneContext {
            crt_filter: CrtFilter::Lottes,
            dark_room: false,
            ..Default::default()
        };
        let params = PhotoCameraParams::random(&mut rng, &scene);
        let aspect = (dims.width as f32) / (dims.height as f32);
        let trig = PrecomputedCameraTrig::new(&params, aspect);

        for gy in 0..8 {
            let ny = (gy as f32 + 0.5) / 8.0 * 2.0 - 1.0;
            for gx in 0..8 {
                let nx = (gx as f32 + 0.5) / 8.0 * 2.0 - 1.0;
                let coord = SensorCoord { nx, ny };
                let u_ref = params.project_photo_to_monitor_uv(coord, aspect);
                let u_fast = trig.project_uv(&params, coord, aspect);
                assert!((u_ref.u - u_fast.u).abs() < 1e-5);
                assert!((u_ref.v - u_fast.v).abs() < 1e-5);
            }
        }

        let (rgba, w_rgba, h_rgba) = render_phone_photo_rgba(&pixels, dims, &scene, &params);
        let (rgb, w_rgb, h_rgb) = render_phone_photo_rgb(&pixels, dims, &scene, &params);
        assert_eq!((w_rgba, h_rgba), (w_rgb, h_rgb));
        assert_eq!(rgb.len(), (w_rgb * h_rgb * 3) as usize);
        for (px4, px3) in rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rgb.as_chunks::<3>().0.iter())
        {
            assert_eq!(&px4[..3], px3.as_slice());
            assert_eq!(px4[3], 255);
        }
    }

    #[test]
    fn test_pure_geometry_and_output_dim_helpers() {
        let center = eval_rounded_rect_aperture(Uv { u: 0.5, v: 0.5 }, 0.03);
        assert!(center.dist < 0.0);
        let outside = eval_rounded_rect_aperture(Uv { u: 1.05, v: 0.5 }, 0.03);
        assert!(outside.dist > 0.0);
        assert!((outside.nx - 1.0).abs() < 1e-5);

        assert_eq!(
            compute_phone_photo_output_dims(ImageDims {
                width: 160,
                height: 120
            }),
            ImageDims {
                width: 160,
                height: 120
            }
        );
        assert_eq!(
            compute_phone_photo_output_dims(ImageDims {
                width: 640,
                height: 480
            }),
            ImageDims {
                width: 1920,
                height: 1440
            }
        );
    }
}
