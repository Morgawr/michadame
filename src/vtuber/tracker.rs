use super::model_sync::{
    are_vtuber_models_installed, detector_model_path, landmarks_model_path,
    VTUBER_MODELS_READY_PINNED,
};
use super::rig::{solve_rig_from_mediapipe_478, TrackingRigFrame};
use crate::devices::webcam::WebcamFrame;
use crate::video::decoder::monotonic_nanos;
use glam::{Vec2, Vec3};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::Duration;
use tract_onnx::prelude::*;

type RunnableOnnxModel =
    SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VtuberTrackerStatus {
    IdleNoCamera,
    ModelsMissing,
    LoadingModels,
    AcquiringFace,
    Tracking,
    Error(String),
}

impl VtuberTrackerStatus {
    pub fn short_label(&self) -> &str {
        match self {
            Self::IdleNoCamera => "Idle (No Camera)",
            Self::ModelsMissing => "Tracker Models Not Installed",
            Self::LoadingModels => "Loading Tracker...",
            Self::AcquiringFace => "Searching for Face...",
            Self::Tracking => "Tracking Active",
            Self::Error(_) => "Tracker Error",
        }
    }
}

#[derive(Default)]
pub struct SharedTrackingState {
    pub latest_frame: Option<TrackingRigFrame>,
    pub status: Option<VtuberTrackerStatus>,
}

pub struct VtuberTrackerHandle {
    pub frame_tx: crossbeam_channel::Sender<Arc<WebcamFrame>>,
    pub frame_drop_rx: crossbeam_channel::Receiver<Arc<WebcamFrame>>,
    pub stop_requested: Arc<AtomicBool>,
    pub reload_models: Arc<AtomicBool>,
    pub thread_handle: Option<thread::JoinHandle<()>>,
}

impl Drop for VtuberTrackerHandle {
    fn drop(&mut self) {
        self.stop_requested.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread_handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                let _ = thread::Builder::new()
                    .name("vtuber-tracker-reaper".to_string())
                    .spawn(move || {
                        let _ = handle.join();
                    });
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct FaceRoi {
    cx: f32,
    cy: f32,
    size: f32,
    angle_rad: f32,
}

struct LoadedTrackerModels {
    detector: RunnableOnnxModel,
    landmarks: RunnableOnnxModel,
}

fn load_onnx_models(models_dir: &Path) -> Result<LoadedTrackerModels, String> {
    let det_path = detector_model_path(models_dir);
    let lm_path = landmarks_model_path(models_dir);

    let detector = tract_onnx::onnx()
        .model_for_path(&det_path)
        .map_err(|e| format!("Failed to parse {}: {e}", det_path.display()))?
        .into_optimized()
        .map_err(|e| format!("Failed to optimize BlazeFace ONNX: {e}"))?
        .into_runnable()
        .map_err(|e| format!("Failed to prepare BlazeFace ONNX: {e}"))?;

    let mut lm_model = tract_onnx::onnx()
        .model_for_path(&lm_path)
        .map_err(|e| format!("Failed to parse {}: {e}", lm_path.display()))?;
    lm_model
        .set_input_fact(
            0,
            InferenceFact::dt_shape(f32::datum_type(), [1, 256, 256, 3]),
        )
        .map_err(|e| format!("Failed to set FaceMesh input shape: {e}"))?;
    let landmarks = lm_model
        .into_optimized()
        .map_err(|e| format!("Failed to optimize FaceMesh ONNX: {e}"))?
        .into_runnable()
        .map_err(|e| format!("Failed to prepare FaceMesh ONNX: {e}"))?;

    VTUBER_MODELS_READY_PINNED.store(true, Ordering::Relaxed);
    Ok(LoadedTrackerModels {
        detector,
        landmarks,
    })
}

pub fn start_vtuber_tracker(
    models_dir: PathBuf,
    shared: Arc<Mutex<SharedTrackingState>>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
) -> Result<VtuberTrackerHandle, String> {
    let (frame_tx, frame_rx) = crossbeam_channel::bounded::<Arc<WebcamFrame>>(1);
    let frame_drop_rx = frame_rx.clone();
    let stop_requested = Arc::new(AtomicBool::new(false));
    let reload_models = Arc::new(AtomicBool::new(false));

    let worker = TrackerWorker {
        models_dir,
        frame_rx,
        shared,
        request_repaint,
        stop_requested: Arc::clone(&stop_requested),
        reload_models: Arc::clone(&reload_models),
        loaded: None,
        load_failed: false,
        current_roi: None,
        crop_buf: vec![0.0f32; 256 * 256 * 3],
        det_buf: vec![0.0f32; 3 * 128 * 128],
        landmarks_norm: Vec::with_capacity(478),
    };

    let thread_handle = thread::Builder::new()
        .name("vtuber-tracker".to_string())
        .spawn(move || worker.run())
        .map_err(|e| format!("Failed to spawn VTuber tracker thread: {e}"))?;

    Ok(VtuberTrackerHandle {
        frame_tx,
        frame_drop_rx,
        stop_requested,
        reload_models,
        thread_handle: Some(thread_handle),
    })
}

fn set_status(shared: &Arc<Mutex<SharedTrackingState>>, status: VtuberTrackerStatus) {
    if let Ok(mut guard) = shared.lock() {
        guard.status = Some(status);
    }
}

struct TrackerWorker {
    models_dir: PathBuf,
    frame_rx: crossbeam_channel::Receiver<Arc<WebcamFrame>>,
    shared: Arc<Mutex<SharedTrackingState>>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    stop_requested: Arc<AtomicBool>,
    reload_models: Arc<AtomicBool>,
    loaded: Option<LoadedTrackerModels>,
    load_failed: bool,
    current_roi: Option<FaceRoi>,
    crop_buf: Vec<f32>,
    det_buf: Vec<f32>,
    landmarks_norm: Vec<Vec3>,
}

impl TrackerWorker {
    fn run(mut self) {
        while !self.stop_requested.load(Ordering::Relaxed) {
            if self.reload_models.swap(false, Ordering::AcqRel) {
                self.loaded = None;
                self.load_failed = false;
                self.current_roi = None;
            }
            self.ensure_models_loaded();
            let frame = match self.frame_rx.recv_timeout(Duration::from_millis(60)) {
                Ok(f) => f,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            };
            self.process_frame(&frame);
        }
    }

    fn ensure_models_loaded(&mut self) {
        if self.loaded.is_some() || self.load_failed {
            return;
        }
        if !are_vtuber_models_installed(&self.models_dir) {
            set_status(&self.shared, VtuberTrackerStatus::ModelsMissing);
            return;
        }
        set_status(&self.shared, VtuberTrackerStatus::LoadingModels);
        (self.request_repaint)();
        match load_onnx_models(&self.models_dir) {
            Ok(m) => {
                self.loaded = Some(m);
                set_status(&self.shared, VtuberTrackerStatus::AcquiringFace);
            }
            Err(e) => {
                tracing::error!("VTuber tracker model load failed: {}", e);
                self.load_failed = true;
                set_status(&self.shared, VtuberTrackerStatus::Error(e));
            }
        }
        (self.request_repaint)();
    }

    fn process_frame(&mut self, frame: &WebcamFrame) {
        if self.loaded.is_none() || !is_valid_webcam_frame(frame) {
            return;
        }
        let Some(roi) = self.acquire_or_reuse_roi(frame) else {
            self.mark_face_lost(0.0);
            return;
        };
        sample_aligned_rgb_crop_nhwc(frame, roi, 256, &mut self.crop_buf);
        let Some(outputs) = self.run_landmarks_inference() else {
            return;
        };
        let confidence = parse_presence_confidence(&outputs);
        if confidence < 0.50 {
            self.current_roi = None;
            self.mark_face_lost(confidence);
            return;
        }
        let Some(next_roi) =
            extract_landmarks_from_outputs(&outputs, roi, frame, &mut self.landmarks_norm)
        else {
            self.current_roi = None;
            return;
        };
        self.current_roi = Some(next_roi);
        let now_secs = monotonic_nanos() as f64 * 1e-9;
        let rig_frame = solve_rig_from_mediapipe_478(&self.landmarks_norm, confidence, now_secs);
        self.publish_tracking_frame(rig_frame);
    }

    fn acquire_or_reuse_roi(&mut self, frame: &WebcamFrame) -> Option<FaceRoi> {
        if let Some(roi) = self.current_roi {
            return Some(roi);
        }
        let detector = &self.loaded.as_ref()?.detector;
        self.current_roi = detect_face_roi_blazeface(detector, frame, &mut self.det_buf);
        self.current_roi
    }

    fn run_landmarks_inference(&mut self) -> Option<TVec<TValue>> {
        let input_tensor = Tensor::from_shape(&[1, 256, 256, 3], &self.crop_buf).ok()?;
        let landmarks = &self.loaded.as_ref()?.landmarks;
        match landmarks.run(tvec!(input_tensor.into())) {
            Ok(outputs) if outputs.len() >= 2 => Some(outputs),
            _ => {
                self.current_roi = None;
                None
            }
        }
    }

    fn mark_face_lost(&self, confidence: f32) {
        let now_secs = monotonic_nanos() as f64 * 1e-9;
        if let Ok(mut guard) = self.shared.lock() {
            if let Some(prev) = &mut guard.latest_frame {
                prev.tracked = false;
                prev.confidence = confidence;
                prev.timestamp_secs = now_secs;
            }
            guard.status = Some(VtuberTrackerStatus::AcquiringFace);
        }
        (self.request_repaint)();
    }

    fn publish_tracking_frame(&self, rig_frame: TrackingRigFrame) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.latest_frame = Some(rig_frame);
            guard.status = Some(VtuberTrackerStatus::Tracking);
        }
        (self.request_repaint)();
    }
}

fn is_valid_webcam_frame(frame: &WebcamFrame) -> bool {
    frame.width >= 16
        && frame.height >= 16
        && frame.rgba.len() >= (frame.width * frame.height * 4) as usize
}

fn parse_presence_confidence(outputs: &[TValue]) -> f32 {
    let presence_logit = outputs[1]
        .as_slice::<f32>()
        .ok()
        .and_then(|s| s.first().copied())
        .unwrap_or(-10.0);
    1.0 / (1.0 + (-presence_logit).exp())
}

fn extract_landmarks_from_outputs(
    outputs: &[TValue],
    roi: FaceRoi,
    frame: &WebcamFrame,
    landmarks_norm: &mut Vec<Vec3>,
) -> Option<FaceRoi> {
    let coords_raw = outputs[0].as_slice::<f32>().ok()?;
    let num_pts = coords_raw.len() / 3;
    if num_pts < 468 {
        return None;
    }
    Some(map_crop_landmarks_to_isotropic(
        &coords_raw[..num_pts.min(478) * 3],
        roi,
        frame,
        landmarks_norm,
    ))
}

struct MeshBoundsTracker {
    min_px: f32,
    max_px: f32,
    min_py: f32,
    max_py: f32,
    p33: Vec2,
    p263: Vec2,
}

impl MeshBoundsTracker {
    fn new() -> Self {
        Self {
            min_px: f32::INFINITY,
            max_px: f32::NEG_INFINITY,
            min_py: f32::INFINITY,
            max_py: f32::NEG_INFINITY,
            p33: Vec2::ZERO,
            p263: Vec2::ZERO,
        }
    }

    fn record(&mut self, idx: usize, pt: Vec2) {
        if idx < 468 {
            self.min_px = self.min_px.min(pt.x);
            self.max_px = self.max_px.max(pt.x);
            self.min_py = self.min_py.min(pt.y);
            self.max_py = self.max_py.max(pt.y);
        }
        if idx == 33 {
            self.p33 = pt;
        } else if idx == 263 {
            self.p263 = pt;
        }
    }

    fn into_next_roi(self) -> FaceRoi {
        let span = (self.max_px - self.min_px)
            .max(self.max_py - self.min_py)
            .max(32.0);
        let next_angle = (self.p263.y - self.p33.y).atan2(self.p263.x - self.p33.x);
        FaceRoi {
            cx: 0.5 * (self.min_px + self.max_px),
            cy: 0.5 * (self.min_py + self.max_py),
            size: span * 1.48,
            angle_rad: next_angle,
        }
    }
}

fn map_crop_landmarks_to_isotropic(
    coords_raw: &[f32],
    roi: FaceRoi,
    frame: &WebcamFrame,
    landmarks_norm: &mut Vec<Vec3>,
) -> FaceRoi {
    let cos_a = roi.angle_rad.cos();
    let sin_a = roi.angle_rad.sin();
    let h_f = frame.height as f32;
    let inv_scale = 1.0 / (frame.width as f32).max(1.0);

    landmarks_norm.clear();
    let mut bounds = MeshBoundsTracker::new();

    for (idx, xyz) in coords_raw.as_chunks::<3>().0.iter().enumerate() {
        let nx = xyz[0] * (1.0 / 256.0) - 0.5;
        let ny = xyz[1] * (1.0 / 256.0) - 0.5;
        let nz = xyz[2] * (1.0 / 256.0);

        let px = roi.cx + (nx * cos_a - ny * sin_a) * roi.size;
        let py = roi.cy + (nx * sin_a + ny * cos_a) * roi.size;
        let pz = nz * roi.size;

        bounds.record(idx, Vec2::new(px, py));
        let iso_x = px * inv_scale;
        let iso_y = (py - 0.5 * h_f) * inv_scale + 0.5;
        landmarks_norm.push(Vec3::new(iso_x, iso_y, pz * inv_scale));
    }

    bounds.into_next_roi()
}

fn fill_blazeface_input(frame: &WebcamFrame, det_buf_nchw: &mut [f32]) {
    let plane = 128 * 128;
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    let rgba = &frame.rgba;

    for dy in 0..128usize {
        let sy = (((dy * src_h) + src_h / 2) / 128).min(src_h - 1);
        for dx in 0..128usize {
            let sx = (((dx * src_w) + src_w / 2) / 128).min(src_w - 1);
            let off = (sy * src_w + sx) * 4;
            let idx = dy * 128 + dx;
            det_buf_nchw[idx] = rgba[off] as f32 * (1.0 / 255.0);
            det_buf_nchw[plane + idx] = rgba[off + 1] as f32 * (1.0 / 255.0);
            det_buf_nchw[2 * plane + idx] = rgba[off + 2] as f32 * (1.0 / 255.0);
        }
    }
}

fn detection_to_roi(det: &[f32; 16], frame_size: Vec2) -> Option<(f32, FaceRoi)> {
    let (top_y, top_x, bot_y, bot_x) = (det[0], det[1], det[2], det[3]);
    let bw = (bot_x - top_x) * frame_size.x;
    let bh = (bot_y - top_y) * frame_size.y;
    if bw < 16.0 || bh < 16.0 {
        return None;
    }
    let (mut e1x, mut e1y) = (det[4] * frame_size.x, det[5] * frame_size.y);
    let (mut e2x, mut e2y) = (det[6] * frame_size.x, det[7] * frame_size.y);
    if e1x > e2x {
        std::mem::swap(&mut e1x, &mut e2x);
        std::mem::swap(&mut e1y, &mut e2y);
    }
    let roi = FaceRoi {
        cx: 0.5 * (top_x + bot_x) * frame_size.x,
        cy: 0.5 * (top_y + bot_y) * frame_size.y,
        size: bw.max(bh) * 1.55,
        angle_rad: (e2y - e1y).atan2(e2x - e1x),
    };
    Some((bw * bh, roi))
}

fn detect_face_roi_blazeface(
    detector: &RunnableOnnxModel,
    frame: &WebcamFrame,
    det_buf_nchw: &mut [f32],
) -> Option<FaceRoi> {
    fill_blazeface_input(frame, det_buf_nchw);

    let img_tensor = Tensor::from_shape(&[1, 3, 128, 128], det_buf_nchw).ok()?;
    let outs = detector
        .run(tvec!(
            img_tensor.into(),
            tensor1(&[0.45f32]).into(),
            tensor1(&[4i64]).into(),
            tensor1(&[0.3f32]).into(),
        ))
        .ok()?;
    let boxes = outs.first()?.as_slice::<f32>().ok()?;
    let frame_size = Vec2::new(frame.width as f32, frame.height as f32);

    boxes
        .as_chunks::<16>()
        .0
        .iter()
        .filter_map(|det| detection_to_roi(det, frame_size))
        .max_by(|(a, _), (b, _)| a.total_cmp(b))
        .map(|(_, roi)| roi)
}

fn sample_bilinear_rgb(frame: &WebcamFrame, pos: Vec2) -> [f32; 3] {
    let x0 = pos.x.floor() as usize;
    let y0 = pos.y.floor() as usize;
    let x1 = (x0 + 1).min(frame.width as usize - 1);
    let y1 = (y0 + 1).min(frame.height as usize - 1);
    let fx = pos.x - x0 as f32;
    let fy = pos.y - y0 as f32;
    let stride = frame.width as usize * 4;
    let rgba = &frame.rgba;

    let i00 = y0 * stride + x0 * 4;
    let i10 = y0 * stride + x1 * 4;
    let i01 = y1 * stride + x0 * 4;
    let i11 = y1 * stride + x1 * 4;

    let w00 = (1.0 - fx) * (1.0 - fy) * (1.0 / 255.0);
    let w10 = fx * (1.0 - fy) * (1.0 / 255.0);
    let w01 = (1.0 - fx) * fy * (1.0 / 255.0);
    let w11 = fx * fy * (1.0 / 255.0);

    std::array::from_fn(|c| {
        rgba[i00 + c] as f32 * w00
            + rgba[i10 + c] as f32 * w10
            + rgba[i01 + c] as f32 * w01
            + rgba[i11 + c] as f32 * w11
    })
}

/// Samples an oriented `dst_dim x dst_dim` NHWC RGB `[0..1]` tensor from `frame` using bilinear filtering.
fn sample_aligned_rgb_crop_nhwc(
    frame: &WebcamFrame,
    roi: FaceRoi,
    dst_dim: usize,
    out_nhwc: &mut [f32],
) {
    let cos_a = roi.angle_rad.cos();
    let sin_a = roi.angle_rad.sin();
    let inv_dim = 1.0 / dst_dim as f32;
    let max_x = (frame.width.saturating_sub(1)) as f32;
    let max_y = (frame.height.saturating_sub(1)) as f32;

    for v in 0..dst_dim {
        let ny = (v as f32 + 0.5) * inv_dim - 0.5;
        for u in 0..dst_dim {
            let nx = (u as f32 + 0.5) * inv_dim - 0.5;
            let sx = (roi.cx + (nx * cos_a - ny * sin_a) * roi.size).clamp(0.0, max_x);
            let sy = (roi.cy + (nx * sin_a + ny * cos_a) * roi.size).clamp(0.0, max_y);
            let rgb = sample_bilinear_rgb(frame, Vec2::new(sx, sy));
            let dst_off = (v * dst_dim + u) * 3;
            out_nhwc[dst_off..dst_off + 3].copy_from_slice(&rgb);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sample_aligned_rgb_crop_nhwc_preserves_center_pixel() {
        let mut rgba = vec![0u8; 64 * 64 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            *px = [50, 100, 200, 255];
        }
        let frame = WebcamFrame {
            width: 64,
            height: 64,
            rgba,
        };
        let mut out = vec![0.0f32; 16 * 16 * 3];
        let roi = FaceRoi {
            cx: 32.0,
            cy: 32.0,
            size: 32.0,
            angle_rad: 0.4,
        };
        sample_aligned_rgb_crop_nhwc(&frame, roi, 16, &mut out);
        assert!((out[0] - 50.0 / 255.0).abs() < 1e-4);
        assert!((out[1] - 100.0 / 255.0).abs() < 1e-4);
        assert!((out[2] - 200.0 / 255.0).abs() < 1e-4);
    }
}
