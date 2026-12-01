use crate::video::types::{checkout_frame_buffer, ColorRange, RawFrame};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

extern "C" {
    fn michadame_deck_capture_start(
        target: *const c_char,
        frame: unsafe extern "C" fn(*mut c_void, *const u8, u32, u32, u32, u32, u32),
        state: unsafe extern "C" fn(*mut c_void, i32, *const c_char),
        data: *mut c_void,
    ) -> *mut c_void;
    fn michadame_deck_capture_stop(capture: *mut c_void);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelOrder {
    Rgbx,
    Bgrx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelLayout {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub order: PixelOrder,
}

pub struct CaptureSink {
    pub repaint: Arc<dyn Fn() + Send + Sync>,
    pub drops: Arc<AtomicU64>,
    pub color_range: Arc<AtomicU8>,
}

struct Callbacks {
    tx: crossbeam_channel::Sender<Arc<RawFrame>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    drops: Arc<AtomicU64>,
    color_range: Arc<AtomicU8>,
    received: AtomicU64,
    error: Mutex<Option<String>>,
    started: Instant,
    limiter: Mutex<FrameLimiter>,
}

impl Callbacks {
    fn new(tx: crossbeam_channel::Sender<Arc<RawFrame>>, sink: CaptureSink) -> Self {
        Self {
            tx,
            repaint: sink.repaint,
            drops: sink.drops,
            color_range: sink.color_range,
            received: AtomicU64::new(0),
            error: Mutex::new(None),
            started: Instant::now(),
            limiter: Mutex::new(FrameLimiter::default()),
        }
    }
}

/// Gamescope advertises variable-rate (0/1) PipeWire video. Limit expensive
/// copies/repaints as well as presentation, while preserving 60 FPS cadence
/// from 90/120/144 Hz sources and tolerating normal callback jitter.
#[derive(Default)]
struct FrameLimiter {
    next: Option<Duration>,
}

impl FrameLimiter {
    fn accept(&mut self, now: Duration) -> bool {
        let period = super::frame_interval(true);
        if self
            .next
            .is_some_and(|next| now + Duration::from_millis(1) < next)
        {
            return false;
        }
        let next = self.next.unwrap_or(now) + period;
        self.next = Some(if next <= now { now + period } else { next });
        true
    }
}

pub struct Capture {
    handle: *mut c_void,
    callbacks: Box<Callbacks>,
    pub rx: crossbeam_channel::Receiver<Arc<RawFrame>>,
    started: Instant,
}

unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

impl Capture {
    pub fn start(target: &str, sink: CaptureSink) -> Option<Self> {
        let target = CString::new(target).ok()?;
        let (tx, rx) = crossbeam_channel::bounded(2);
        let mut callbacks = Box::new(Callbacks::new(tx, sink));
        let handle = unsafe {
            michadame_deck_capture_start(
                target.as_ptr(),
                on_frame,
                on_state,
                (&mut *callbacks as *mut Callbacks).cast(),
            )
        };
        if handle.is_null() {
            return None;
        }
        tracing::info!(
            "Steam Deck shared-memory PipeWire capture connected to {}",
            target.to_string_lossy()
        );
        Some(Self {
            handle,
            callbacks,
            rx,
            started: Instant::now(),
        })
    }

    pub fn failure(&self) -> Option<String> {
        self.callbacks
            .error
            .lock()
            .ok()
            .and_then(|e| e.clone())
            .or_else(|| {
                (self.callbacks.received.load(Ordering::Acquire) == 0
                    && self.started.elapsed() > Duration::from_secs(30))
                .then(|| {
                    "PipeWire connected but delivered no video frames within 30 seconds".into()
                })
            })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            michadame_deck_capture_stop(self.handle);
        }
    }
}

unsafe extern "C" fn on_state(data: *mut c_void, state: i32, error: *const c_char) {
    let callbacks = &*data.cast::<Callbacks>();
    if state != -1 {
        return;
    }
    let message = if error.is_null() {
        "Unknown PipeWire capture error".into()
    } else {
        CStr::from_ptr(error).to_string_lossy().into_owned()
    };
    if let Ok(mut stored) = callbacks.error.lock() {
        *stored = Some(message);
    }
    (callbacks.repaint)();
}

#[inline(always)]
fn swizzle_bgrx_word(px: u32) -> u32 {
    0xFF00_0000 | (px & 0x0000_FF00) | ((px & 0x00FF_0000) >> 16) | ((px & 0x0000_00FF) << 16)
}

#[inline(always)]
fn set_opaque_alpha(px: u32) -> u32 {
    px | 0xFF00_0000
}

#[inline(always)]
fn convert_block_16(in_blk: &[u8; 16], out_blk: &mut [u8; 16], transform: impl Fn(u32) -> u32) {
    let (in_pxs, _) = in_blk.as_chunks::<4>();
    let (out_pxs, _) = out_blk.as_chunks_mut::<4>();
    for (src_px, dst_px) in in_pxs.iter().zip(out_pxs) {
        *dst_px = transform(u32::from_le_bytes(*src_px)).to_le_bytes();
    }
}

#[inline(always)]
fn convert_slice_with(src: &[u8], dst: &mut [u8], transform: impl Fn(u32) -> u32) {
    let (src_chunks, src_rem) = src.as_chunks::<16>();
    let (dst_chunks, dst_rem) = dst.as_chunks_mut::<16>();
    for (in_blk, out_blk) in src_chunks.iter().zip(dst_chunks) {
        convert_block_16(in_blk, out_blk, &transform);
    }
    let (src_tail, _) = src_rem.as_chunks::<4>();
    let (dst_tail, _) = dst_rem.as_chunks_mut::<4>();
    for (in_px, out_px) in src_tail.iter().zip(dst_tail) {
        *out_px = transform(u32::from_le_bytes(*in_px)).to_le_bytes();
    }
}

#[inline]
fn convert_xrgb_slice_to_rgba(src: &[u8], dst: &mut [u8], order: PixelOrder) {
    match order {
        PixelOrder::Bgrx => convert_slice_with(src, dst, swizzle_bgrx_word),
        PixelOrder::Rgbx => convert_slice_with(src, dst, set_opaque_alpha),
    }
}

/// Copy only visible pixels into a pooled frame buffer, respecting padded scanlines and
/// normalizing BGRx/RGBx to opaque RGBA using SIMD-vectorizable `u32` chunked operations.
pub fn rgba_pixels(bytes: &[u8], layout: PixelLayout) -> Option<Vec<u8>> {
    if layout.width == 0 || layout.height == 0 || layout.width > 8192 || layout.height > 8192 {
        return None;
    }
    let row_bytes = (layout.width as usize).checked_mul(4)?;
    let stride = layout.stride as usize;
    if stride < row_bytes {
        return None;
    }
    let needed = (layout.height as usize - 1)
        .checked_mul(stride)?
        .checked_add(row_bytes)?;
    if bytes.len() < needed {
        return None;
    }
    let total_bytes = row_bytes.checked_mul(layout.height as usize)?;
    let mut rgba = checkout_frame_buffer(total_bytes);
    if stride == row_bytes {
        convert_xrgb_slice_to_rgba(&bytes[..total_bytes], &mut rgba, layout.order);
        return Some(rgba);
    }
    for (y, dst_row) in rgba.chunks_exact_mut(row_bytes).enumerate() {
        let src_start = y * stride;
        convert_xrgb_slice_to_rgba(
            &bytes[src_start..src_start + row_bytes],
            dst_row,
            layout.order,
        );
    }
    Some(rgba)
}

fn handle_captured_frame(callbacks: &Callbacks, bytes: &[u8], layout: PixelLayout) {
    if callbacks.tx.is_full() {
        callbacks.drops.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let Ok(mut limiter) = callbacks.limiter.lock() else {
        return;
    };
    if !limiter.accept(callbacks.started.elapsed()) {
        return;
    }
    drop(limiter);
    let Some(rgba) = rgba_pixels(bytes, layout) else {
        return;
    };
    let raw = Arc::new(RawFrame {
        captured_at: crate::replay::now_us(),
        rate: crate::replay::config::Rate { num: 60, den: 1 },
        width: layout.width,
        height: layout.height,
        data: rgba,
        format: ffmpeg_next::format::Pixel::RGBA,
        color_range: ColorRange::from_u8(callbacks.color_range.load(Ordering::Relaxed)),
    });
    if callbacks.received.fetch_add(1, Ordering::AcqRel) == 0 {
        tracing::info!(
            "Steam Deck video received first frame: {}x{}",
            layout.width,
            layout.height
        );
    }
    let _ = callbacks.tx.try_send(raw);
    (callbacks.repaint)();
}

unsafe extern "C" fn on_frame(
    data: *mut c_void,
    pixels: *const u8,
    size: u32,
    width: u32,
    height: u32,
    stride: u32,
    bgr: u32,
) {
    if pixels.is_null() || size > 256 * 1024 * 1024 {
        return;
    }
    let callbacks = &*data.cast::<Callbacks>();
    let layout = PixelLayout {
        width,
        height,
        stride,
        order: if bgr != 0 {
            PixelOrder::Bgrx
        } else {
            PixelOrder::Rgbx
        },
    };
    let bytes = std::slice::from_raw_parts(pixels, size as usize);
    handle_captured_frame(callbacks, bytes, layout);
}

fn receive_frames(state: &mut crate::app::AppState) {
    let Some(deck) = state.steam_deck.as_mut() else {
        return;
    };
    let Some(capture) = deck.video_capture.as_ref() else {
        return;
    };
    while let Ok(frame) = capture.rx.try_recv() {
        if let Some(hook) = &mut state.gamescope_hook {
            hook.initial_resolution = (frame.width, frame.height);
        }
        state.latest_frame = Some(frame);
        state.video_frames_since_last_check += 1;
        deck.capture_failures = 0;
    }
    if let Some(error) = capture.failure() {
        tracing::warn!("Steam Deck video capture failed: {error}");
        deck.capture_error = Some(error);
        deck.video_capture = None;
        deck.capture_target = None;
        deck.capture_scan = None;
        deck.capture_failures += 1;
    }
}

fn maybe_start_capture(state: &mut crate::app::AppState, ctx: &eframe::egui::Context) {
    let Some(deck) = state.steam_deck.as_mut() else {
        return;
    };
    if deck.video_capture.is_some() || state.gamescope_hook.is_none() {
        return;
    }
    let Some(target) = deck.capture_target.as_deref() else {
        return;
    };
    let repaint_ctx = ctx.clone();
    let sink = CaptureSink {
        repaint: Arc::new(move || repaint_ctx.request_repaint()),
        drops: state.hardware.video_queue_drops.clone(),
        color_range: state.color_range.clone(),
    };
    deck.video_capture = Capture::start(target, sink);
    if deck.video_capture.is_none() {
        deck.capture_error = Some("Could not connect to the game's PipeWire video stream".into());
        deck.capture_failures += 1;
    }
}

pub fn poll(state: &mut crate::app::AppState, ctx: &eframe::egui::Context) {
    if state.steam_deck.is_none() {
        return;
    }
    receive_frames(state);
    maybe_start_capture(state, ctx);
    let failed_error = state
        .steam_deck
        .as_ref()
        .filter(|deck| deck.capture_failures >= 3)
        .map(|deck| deck.capture_error.clone().unwrap_or_default());
    if let Some(error) = failed_error {
        state.stop_stream(ctx);
        state.error(format!("Steam Deck video capture failed: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_limit_preserves_sixty_fps_across_source_rates() {
        for hz in [30u64, 60, 90, 120, 144, 240] {
            let mut limiter = FrameLimiter::default();
            let accepted = (0..hz * 10)
                .filter(|i| limiter.accept(Duration::from_nanos(i * 1_000_000_000 / hz)))
                .count();
            assert!(
                (accepted as i64 - hz.min(60) as i64 * 10).abs() <= 1,
                "{hz} Hz: {accepted} frames"
            );
        }
    }

    #[test]
    fn capture_limit_handles_jitter_and_does_not_replay_a_backlog() {
        let mut limiter = FrameLimiter::default();
        for i in 0..600u64 {
            let timestamp = i * 1_000_000_000 / 60 + if i % 2 == 0 { 0 } else { 400_000 };
            assert!(
                limiter.accept(Duration::from_nanos(timestamp)),
                "Dropped legal frame {i}"
            );
        }
        assert!(limiter.accept(Duration::from_secs(20)));
        for _ in 0..100 {
            assert!(!limiter.accept(Duration::from_secs(20)));
        }
    }

    #[test]
    fn rgba_pixels_swizzles_bgrx_and_rgbx_across_tight_and_padded_strides() {
        // 5 pixels wide (tests 4-pixel 16-byte chunk + 1-pixel tail) x 2 rows with 8-byte stride padding
        let width = 5u32;
        let height = 2u32;
        let stride = 28u32; // 20 visible bytes + 8 padding bytes
        let mut src = vec![0xEEu8; (stride * height) as usize];

        for y in 0..height as usize {
            for x in 0..width as usize {
                let off = y * stride as usize + x * 4;
                src[off] = (10 + y * 20 + x) as u8; // B or R
                src[off + 1] = (50 + y * 10 + x) as u8; // G
                src[off + 2] = (150 + y * 5 + x) as u8; // R or B
                src[off + 3] = 0; // X=0 must become A=255
            }
        }

        let bgr_layout = PixelLayout {
            width,
            height,
            stride,
            order: PixelOrder::Bgrx,
        };
        let bgr_out = rgba_pixels(&src, bgr_layout).unwrap();
        assert_eq!(bgr_out.len(), (width * height * 4) as usize);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let dst_off = (y * width as usize + x) * 4;
                assert_eq!(bgr_out[dst_off], (150 + y * 5 + x) as u8);
                assert_eq!(bgr_out[dst_off + 1], (50 + y * 10 + x) as u8);
                assert_eq!(bgr_out[dst_off + 2], (10 + y * 20 + x) as u8);
                assert_eq!(bgr_out[dst_off + 3], 255);
            }
        }

        let rgb_layout = PixelLayout {
            order: PixelOrder::Rgbx,
            ..bgr_layout
        };
        let rgb_out = rgba_pixels(&src, rgb_layout).unwrap();
        assert_eq!(rgb_out.len(), (width * height * 4) as usize);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let dst_off = (y * width as usize + x) * 4;
                assert_eq!(rgb_out[dst_off], (10 + y * 20 + x) as u8);
                assert_eq!(rgb_out[dst_off + 1], (50 + y * 10 + x) as u8);
                assert_eq!(rgb_out[dst_off + 2], (150 + y * 5 + x) as u8);
                assert_eq!(rgb_out[dst_off + 3], 255);
            }
        }
    }
}
