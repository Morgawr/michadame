//! Read back the already-shaded game rectangle, before egui overlays. No second shader render.
//! Budgeted fenced PBO queue; retain unfinished/blocked transfers without waiting.
use super::{config::FrameSize, Runtime, VideoFrame};
use crate::video::gpu::geometry::RenderedArea;
use eframe::glow::{self, HasContext};
use std::{
    cell::Cell,
    collections::VecDeque,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub struct CaptureRequest {
    pub area: RenderedArea,
    pub at: i64,
}

#[derive(Clone)]
pub struct BroadcastSink {
    pub tx: crossbeam_channel::Sender<VideoFrame>,
    pub free_rx: crossbeam_channel::Receiver<Vec<u8>>,
    pub free_tx: crossbeam_channel::Sender<Vec<u8>>,
    pub dropped: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl BroadcastSink {
    pub fn share_buffer(&self, rgba: Vec<u8>) -> super::SharedFrameBytes {
        super::SharedFrameBytes::from_broadcast_pool(rgba, self.free_tx.clone())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SlotFence {
    Gl(glow::Fence),
    #[cfg(test)]
    Mock(u64),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PixelStoreParam {
    pub parameter: u32,
    pub value: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SyncWait {
    pub flags: u32,
    pub timeout: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BufferReadRange {
    pub target: u32,
    pub offset: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BufferAllocSpec {
    pub target: u32,
    pub size: i32,
    pub usage: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TexParam {
    pub target: u32,
    pub parameter: u32,
    pub value: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FboTextureAttachment {
    pub target: u32,
    pub attachment: u32,
    pub textarget: u32,
    pub texture: Option<glow::Texture>,
    pub level: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RectI32 {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BlitSpec {
    pub src: RectI32,
    pub dst: RectI32,
    pub mask: u32,
    pub filter: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FenceSpec {
    pub condition: u32,
    pub flags: u32,
}

struct Slot {
    buffer: glow::Buffer,
    fence: SlotFence,
    at: i64,
    generation: Option<u64>,
    broadcast_sent: bool,
}
// SAFETY: fence handles are opaque. Slots are only accessed by egui paint/on_exit
// with the owning GL context current; no GL operation happens in Drop or a worker.
unsafe impl Send for Slot {}

/// Abstraction over OpenGL readback commands used by [`Readback`] so unit tests
/// can exercise fence/PBO/FBO state machines with a deterministic mock context.
///
/// # Safety
/// Implementors must uphold OpenGL object handle validity and context-threading
/// invariants for all provided `unsafe fn` operations. Callers must only invoke
/// methods while the owning OpenGL context (or test mock) is current on the thread.
pub(crate) unsafe trait GlBackend {
    unsafe fn delete_sync(&self, fence: SlotFence);
    unsafe fn delete_buffer(&self, buffer: glow::Buffer);
    unsafe fn delete_framebuffer(&self, fbo: glow::Framebuffer);
    unsafe fn delete_texture(&self, tex: glow::Texture);
    unsafe fn get_parameter_i32(&self, parameter: u32) -> i32;
    unsafe fn pixel_store_i32(&self, param: PixelStoreParam);
    unsafe fn client_wait_sync(&self, fence: SlotFence, wait: SyncWait) -> u32;
    unsafe fn bind_buffer(&self, target: u32, buffer: Option<glow::Buffer>);
    unsafe fn get_buffer_sub_data(&self, range: BufferReadRange, dst: &mut [u8]);
    unsafe fn create_buffer(&self) -> Result<glow::Buffer, String>;
    unsafe fn buffer_data_size(&self, spec: BufferAllocSpec);
    unsafe fn get_error(&self) -> u32;
    unsafe fn create_texture(&self) -> Result<glow::Texture, String>;
    unsafe fn bind_texture(&self, target: u32, texture: Option<glow::Texture>);
    unsafe fn tex_image_2d_empty(&self, size: FrameSize);
    unsafe fn tex_parameter_i32(&self, param: TexParam);
    unsafe fn create_framebuffer(&self) -> Result<glow::Framebuffer, String>;
    unsafe fn bind_framebuffer(&self, target: u32, framebuffer: Option<glow::Framebuffer>);
    unsafe fn framebuffer_texture_2d(&self, attachment: FboTextureAttachment);
    unsafe fn check_framebuffer_status(&self, target: u32) -> u32;
    unsafe fn is_enabled(&self, parameter: u32) -> bool;
    unsafe fn disable(&self, parameter: u32);
    unsafe fn enable(&self, parameter: u32);
    unsafe fn blit_framebuffer(&self, spec: BlitSpec);
    unsafe fn read_pixels_to_pbo(&self, rect: ReadRect);
    unsafe fn fence_sync(&self, spec: FenceSpec) -> Result<SlotFence, String>;
}

unsafe impl GlBackend for glow::Context {
    unsafe fn delete_sync(&self, fence: SlotFence) {
        match fence {
            SlotFence::Gl(f) => HasContext::delete_sync(self, f),
            #[cfg(test)]
            SlotFence::Mock(_) => {}
        }
    }
    unsafe fn delete_buffer(&self, buffer: glow::Buffer) {
        HasContext::delete_buffer(self, buffer);
    }
    unsafe fn delete_framebuffer(&self, fbo: glow::Framebuffer) {
        HasContext::delete_framebuffer(self, fbo);
    }
    unsafe fn delete_texture(&self, tex: glow::Texture) {
        HasContext::delete_texture(self, tex);
    }
    unsafe fn get_parameter_i32(&self, parameter: u32) -> i32 {
        HasContext::get_parameter_i32(self, parameter)
    }
    unsafe fn pixel_store_i32(&self, param: PixelStoreParam) {
        HasContext::pixel_store_i32(self, param.parameter, param.value);
    }
    unsafe fn client_wait_sync(&self, fence: SlotFence, wait: SyncWait) -> u32 {
        match fence {
            SlotFence::Gl(f) => HasContext::client_wait_sync(self, f, wait.flags, wait.timeout),
            #[cfg(test)]
            SlotFence::Mock(_) => glow::WAIT_FAILED,
        }
    }
    unsafe fn bind_buffer(&self, target: u32, buffer: Option<glow::Buffer>) {
        HasContext::bind_buffer(self, target, buffer);
    }
    unsafe fn get_buffer_sub_data(&self, range: BufferReadRange, dst: &mut [u8]) {
        HasContext::get_buffer_sub_data(self, range.target, range.offset, dst);
    }
    unsafe fn create_buffer(&self) -> Result<glow::Buffer, String> {
        HasContext::create_buffer(self)
    }
    unsafe fn buffer_data_size(&self, spec: BufferAllocSpec) {
        HasContext::buffer_data_size(self, spec.target, spec.size, spec.usage);
    }
    unsafe fn get_error(&self) -> u32 {
        HasContext::get_error(self)
    }
    unsafe fn create_texture(&self) -> Result<glow::Texture, String> {
        HasContext::create_texture(self)
    }
    unsafe fn bind_texture(&self, target: u32, texture: Option<glow::Texture>) {
        HasContext::bind_texture(self, target, texture);
    }
    unsafe fn tex_image_2d_empty(&self, size: FrameSize) {
        HasContext::tex_image_2d(
            self,
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            size.width as i32,
            size.height as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            None,
        );
    }
    unsafe fn tex_parameter_i32(&self, param: TexParam) {
        HasContext::tex_parameter_i32(self, param.target, param.parameter, param.value);
    }
    unsafe fn create_framebuffer(&self) -> Result<glow::Framebuffer, String> {
        HasContext::create_framebuffer(self)
    }
    unsafe fn bind_framebuffer(&self, target: u32, framebuffer: Option<glow::Framebuffer>) {
        HasContext::bind_framebuffer(self, target, framebuffer);
    }
    unsafe fn framebuffer_texture_2d(&self, att: FboTextureAttachment) {
        HasContext::framebuffer_texture_2d(
            self,
            att.target,
            att.attachment,
            att.textarget,
            att.texture,
            att.level,
        );
    }
    unsafe fn check_framebuffer_status(&self, target: u32) -> u32 {
        HasContext::check_framebuffer_status(self, target)
    }
    unsafe fn is_enabled(&self, parameter: u32) -> bool {
        HasContext::is_enabled(self, parameter)
    }
    unsafe fn disable(&self, parameter: u32) {
        HasContext::disable(self, parameter);
    }
    unsafe fn enable(&self, parameter: u32) {
        HasContext::enable(self, parameter);
    }
    unsafe fn blit_framebuffer(&self, spec: BlitSpec) {
        HasContext::blit_framebuffer(
            self,
            spec.src.x0,
            spec.src.y0,
            spec.src.x1,
            spec.src.y1,
            spec.dst.x0,
            spec.dst.y0,
            spec.dst.x1,
            spec.dst.y1,
            spec.mask,
            spec.filter,
        );
    }
    unsafe fn read_pixels_to_pbo(&self, rect: ReadRect) {
        HasContext::read_pixels(
            self,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::BufferOffset(0),
        );
    }
    unsafe fn fence_sync(&self, spec: FenceSpec) -> Result<SlotFence, String> {
        HasContext::fence_sync(self, spec.condition, spec.flags).map(SlotFence::Gl)
    }
}

/// A transient/minimized viewport is not a new recording format. Commit only
/// valid dimensions that remain stable for 300 ms, retaining history meanwhile.
#[derive(Default)]
struct SurfaceState {
    size: (u32, u32),
    candidate: Option<((u32, u32), i64)>,
}
impl SurfaceState {
    /// None pauses readback; Some(true) commits a new recording size.
    fn observe(&mut self, size: (u32, u32), now: i64) -> Option<bool> {
        if size.0 == 0 || size.1 == 0 {
            self.candidate = None;
            return None;
        }
        if size == self.size {
            self.candidate = None;
            return Some(false);
        }
        let since = match self.candidate {
            Some((candidate, since)) if candidate == size => since,
            _ => {
                self.candidate = Some((size, now));
                return None;
            }
        };
        if now - since < 300_000 {
            return None;
        }
        self.size = size;
        self.candidate = None;
        Some(true)
    }
}

pub const MAX_REPLAY_WIDTH: u32 = 1920;
pub const MAX_REPLAY_HEIGHT: u32 = 1080;

pub fn target_capture_dimensions(size: FrameSize) -> FrameSize {
    if size.width == 0 || size.height == 0 {
        return FrameSize {
            width: 0,
            height: 0,
        };
    }
    if size.width <= MAX_REPLAY_WIDTH && size.height <= MAX_REPLAY_HEIGHT {
        return size;
    }
    let scale_w = MAX_REPLAY_WIDTH as f32 / size.width as f32;
    let scale_h = MAX_REPLAY_HEIGHT as f32 / size.height as f32;
    let scale = scale_w.min(scale_h);
    // Keep even dimensions for NV12 video encoding compatibility
    let width = ((size.width as f32 * scale).round() as u32).max(2) & !1;
    let height = ((size.height as f32 * scale).round() as u32).max(2) & !1;
    FrameSize { width, height }
}

fn fbo_from_param(param: i32) -> Option<glow::Framebuffer> {
    if param > 0 {
        std::num::NonZeroU32::new(param as u32).map(glow::NativeFramebuffer)
    } else {
        None
    }
}

fn tex_from_param(param: i32) -> Option<glow::Texture> {
    if param > 0 {
        std::num::NonZeroU32::new(param as u32).map(glow::NativeTexture)
    } else {
        None
    }
}

const TARGET_CAPTURE_INTERVAL_US: f64 = 1_000_000.0 / 60.0;
const CAPTURE_DISCONTINUITY_US: i64 = 100_000;

#[derive(Clone, Copy)]
struct SurfaceObservation {
    size: FrameSize,
    at: i64,
    now: i64,
}

#[derive(Clone, Copy)]
struct CapturePlan {
    size: FrameSize,
    slots: usize,
    bytes: usize,
    generation: u64,
}

#[derive(Clone, Copy)]
struct SavedFboBindings {
    read: Option<glow::Framebuffer>,
    draw: Option<glow::Framebuffer>,
}

#[derive(Clone, Copy)]
struct ReadbackIssueSpec {
    area: RenderedArea,
    at: i64,
    plan: CapturePlan,
}

#[derive(Clone, Copy)]
struct BroadcastFrameMeta {
    size: FrameSize,
    bytes: usize,
    at: i64,
}

#[derive(Clone, Copy)]
struct SlotMeta {
    at: i64,
    generation: u64,
}

#[derive(Clone, Copy)]
struct BlitReadSpec {
    area: RenderedArea,
    target_size: FrameSize,
    saved: SavedFboBindings,
}

#[derive(Clone, Copy)]
struct ReadbackPass {
    request: CaptureRequest,
    plan: CapturePlan,
    should_capture: bool,
}

enum DrainOutcome {
    Continue,
    Stop,
    ReplayBusy,
}

fn record_frame_drop(runtime: Option<&RuntimeView>, broadcast: Option<&BroadcastSink>) {
    if let Some(r) = runtime {
        r.shared.video_dropped.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(bc) = broadcast {
        bc.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe fn set_pack_defaults<G: GlBackend>(gl: &G) {
    gl.pixel_store_i32(PixelStoreParam {
        parameter: glow::PACK_ROW_LENGTH,
        value: 0,
    });
    gl.pixel_store_i32(PixelStoreParam {
        parameter: glow::PACK_SKIP_ROWS,
        value: 0,
    });
    gl.pixel_store_i32(PixelStoreParam {
        parameter: glow::PACK_SKIP_PIXELS,
        value: 0,
    });
    gl.pixel_store_i32(PixelStoreParam {
        parameter: glow::PACK_ALIGNMENT,
        value: 1,
    });
}

unsafe fn restore_pack_defaults<G: GlBackend>(gl: &G) {
    // Restore canonical OpenGL pixel pack defaults without driver round-trip queries.
    // PACK_ROW_LENGTH, PACK_SKIP_ROWS, and PACK_SKIP_PIXELS are already 0.
    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
    gl.pixel_store_i32(PixelStoreParam {
        parameter: glow::PACK_ALIGNMENT,
        value: 4,
    });
}

unsafe fn read_pbo_into_broadcast<G: GlBackend>(
    gl: &G,
    buffer: glow::Buffer,
    bc: &BroadcastSink,
    meta: BroadcastFrameMeta,
) {
    let Ok(mut b_buf) = bc.free_rx.try_recv() else {
        bc.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if b_buf.len() != meta.bytes {
        b_buf.resize(meta.bytes, 0);
    }
    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(buffer));
    gl.get_buffer_sub_data(
        BufferReadRange {
            target: glow::PIXEL_PACK_BUFFER,
            offset: 0,
        },
        &mut b_buf,
    );
    let frame = VideoFrame {
        rgba: bc.share_buffer(b_buf),
        width: meta.size.width,
        height: meta.size.height,
        at: meta.at,
        generation: 0,
    };
    if bc.tx.try_send(frame).is_err() {
        bc.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe fn configure_downscale_texture<G: GlBackend>(gl: &G, tex: glow::Texture, size: FrameSize) {
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_image_2d_empty(size);
    for (parameter, value) in [
        (glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32),
        (glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32),
        (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32),
        (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32),
    ] {
        gl.tex_parameter_i32(TexParam {
            target: glow::TEXTURE_2D,
            parameter,
            value,
        });
    }
}

unsafe fn attach_and_check_fbo<G: GlBackend>(
    gl: &G,
    tex: glow::Texture,
    saved: SavedFboBindings,
) -> Option<glow::Framebuffer> {
    let Ok(fbo) = gl.create_framebuffer() else {
        gl.delete_texture(tex);
        return None;
    };
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
    gl.framebuffer_texture_2d(FboTextureAttachment {
        target: glow::FRAMEBUFFER,
        attachment: glow::COLOR_ATTACHMENT0,
        textarget: glow::TEXTURE_2D,
        texture: Some(tex),
        level: 0,
    });
    let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, saved.read);
    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, saved.draw);
    if status == glow::FRAMEBUFFER_COMPLETE {
        Some(fbo)
    } else {
        gl.delete_framebuffer(fbo);
        gl.delete_texture(tex);
        None
    }
}

#[derive(Default)]
pub struct Readback {
    pending: VecDeque<Slot>,
    free: Vec<glow::Buffer>,
    surface: SurfaceState,
    replay_surface: Option<(u32, u32)>,
    last_at: i64,
    last_seen_at: Cell<i64>,
    last_accepted_at: Cell<i64>,
    next_target_us: Cell<f64>,
    active: Option<std::sync::Weak<super::Shared>>,
    requested: Option<u64>,
    downscale_fbo: Option<glow::Framebuffer>,
    downscale_tex: Option<glow::Texture>,
    downscale_size: (u32, u32),
}

impl Readback {
    fn observe_surface(&mut self, obs: SurfaceObservation) -> Option<bool> {
        if obs.at <= 0 {
            return None;
        }
        self.surface
            .observe((obs.size.width, obs.size.height), obs.now)
    }

    fn release_buffers_with<G: GlBackend>(&mut self, gl: &G) {
        if let Some(shared) = self.active.as_ref().and_then(|w| w.upgrade()) {
            shared.gpu_pending.store(0, Ordering::Relaxed);
        }
        unsafe {
            for slot in self.pending.drain(..) {
                gl.delete_sync(slot.fence);
                gl.delete_buffer(slot.buffer);
            }
            for buffer in self.free.drain(..) {
                gl.delete_buffer(buffer);
            }
            if let Some(fbo) = self.downscale_fbo.take() {
                gl.delete_framebuffer(fbo);
            }
            if let Some(tex) = self.downscale_tex.take() {
                gl.delete_texture(tex);
            }
            self.downscale_size = (0, 0);
        }
        self.last_at = 0;
        self.last_seen_at.set(0);
        self.last_accepted_at.set(0);
        self.next_target_us.set(0.0);
        self.requested = None;
    }

    pub fn destroy(&mut self, gl: &glow::Context) {
        self.destroy_with(gl);
    }

    pub(crate) fn destroy_with<G: GlBackend>(&mut self, gl: &G) {
        self.release_buffers_with(gl);
        self.surface = SurfaceState::default();
        self.replay_surface = None;
        self.active = None;
    }

    /// Rate-limit capture requests to ~60 FPS (16,666.67 us target period)
    /// while preserving fractional phase across arbitrary display refresh rates
    /// (59.94, 60, 65, 75, 90, 120, 144 Hz).
    pub fn should_capture(&self, at: i64) -> bool {
        let prev_accepted = self.last_at.max(self.last_accepted_at.get());
        let prev_seen = self.last_seen_at.get().max(prev_accepted);
        if at <= 0 || at <= prev_accepted || at <= prev_seen {
            return false;
        }
        self.last_seen_at.set(at);
        if prev_seen <= 0 || (at - prev_seen) > CAPTURE_DISCONTINUITY_US {
            self.last_accepted_at.set(at);
            self.next_target_us
                .set(at as f64 + TARGET_CAPTURE_INTERVAL_US);
            return true;
        }
        let dt = (at - prev_seen) as f64;
        let target = self.next_target_us.get();
        if (at as f64) + 0.5 * dt >= target {
            self.last_accepted_at.set(at);
            let mut next = target + TARGET_CAPTURE_INTERVAL_US;
            if next < (at as f64) + 0.5 * TARGET_CAPTURE_INTERVAL_US {
                next = (at as f64) + TARGET_CAPTURE_INTERVAL_US;
            }
            self.next_target_us.set(next);
            true
        } else {
            false
        }
    }

    pub fn capture(
        &mut self,
        gl: &glow::Context,
        runtime: Option<&RuntimeView>,
        broadcast: Option<&BroadcastSink>,
        request: CaptureRequest,
    ) {
        self.capture_with(gl, runtime, broadcast, request);
    }

    fn sync_active_runtime<G: GlBackend>(&mut self, gl: &G, running_replay: Option<&RuntimeView>) {
        if let Some(runtime) = running_replay {
            let same_runtime = self
                .active
                .as_ref()
                .and_then(|w| w.upgrade())
                .is_some_and(|old| std::sync::Arc::ptr_eq(&old, &runtime.shared));
            if !same_runtime {
                self.destroy_with(gl);
                self.active = Some(std::sync::Arc::downgrade(&runtime.shared));
            }
            return;
        }
        let Some(active) = self.active.as_ref().and_then(|w| w.upgrade()) else {
            if self.active.is_some() {
                self.active = None;
                self.replay_surface = None;
            }
            return;
        };
        // Replay is paused (e.g. during Twitch pre-roll/outro) or has stopped while
        // Broadcast continues capturing. Clear `gpu_pending` so the replay worker does
        // not treat paused capture as a GPU backlog, while preserving `active` and
        // `replay_surface` so Replay resumes cleanly without resetting its encoder.
        active.gpu_pending.store(0, Ordering::Relaxed);
        if active.stop.load(Ordering::Acquire) {
            self.active = None;
            self.replay_surface = None;
        }
    }

    fn validate_replay_plan(
        runtime: &RuntimeView,
        size: FrameSize,
    ) -> Option<super::config::QueuePlan> {
        let Some(plan) = runtime.config.queue_plan(size) else {
            stop_replay_with_error(
                Some(runtime),
                "Replay stopped: work queue or RAM budget is too small for this image size".into(),
            );
            return None;
        };
        if plan
            .overhead
            .saturating_add(runtime.shared.clipboard.bytes())
            >= runtime.config.budget()
        {
            stop_replay_with_error(
                Some(runtime),
                "Replay stopped: RAM budget is too small for this surface and the clipboard clip"
                    .into(),
            );
            return None;
        }
        Some(plan)
    }

    fn plan_replay_capture(
        &mut self,
        runtime: &RuntimeView,
        size: FrameSize,
    ) -> Option<CapturePlan> {
        let plan = Self::validate_replay_plan(runtime, size)?;
        let generation = runtime.shared.generation.load(Ordering::Acquire);
        runtime
            .shared
            .staging_bytes
            .fetch_max(plan.overhead, Ordering::AcqRel);
        runtime
            .shared
            .queue_slots
            .store(plan.slots, Ordering::Relaxed);
        runtime
            .shared
            .queue_bytes
            .store(plan.queue_bytes, Ordering::Relaxed);
        if self.requested != Some(generation)
            && runtime
                .queue
                .request(super::queue::PoolRequest { generation, plan })
        {
            self.requested = Some(generation);
        }
        Some(CapturePlan {
            size,
            slots: plan.slots,
            bytes: plan.frame_bytes,
            generation,
        })
    }

    fn prepare_capture_plan<G: GlBackend>(
        &mut self,
        gl: &G,
        running_replay: Option<&RuntimeView>,
        request: CaptureRequest,
    ) -> Option<CapturePlan> {
        let capture_size = target_capture_dimensions(FrameSize {
            width: request.area.width,
            height: request.area.height,
        });
        // Missing/stale capture timestamps cannot establish a new recording
        // epoch. Real stream restarts already disable replay. In particular,
        // never confuse an out-of-order frame with a backwards system clock.
        let resized = self.observe_surface(SurfaceObservation {
            size: capture_size,
            at: request.at,
            now: super::now_us(),
        })?;
        if resized {
            self.release_buffers_with(gl);
        }
        if let Some(runtime) = running_replay {
            self.sync_replay_surface(gl, runtime, capture_size, resized);
            self.plan_replay_capture(runtime, capture_size)
        } else {
            Some(CapturePlan {
                size: capture_size,
                slots: 4,
                bytes: capture_size.width as usize * capture_size.height as usize * 4,
                generation: 0,
            })
        }
    }

    fn sync_replay_surface<G: GlBackend>(
        &mut self,
        gl: &G,
        runtime: &RuntimeView,
        size: FrameSize,
        resized: bool,
    ) {
        let pair = (size.width, size.height);
        if self.replay_surface == Some(pair) {
            return;
        }
        if !resized {
            self.release_buffers_with(gl);
        }
        if self.replay_surface.is_some() || resized {
            runtime.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.replay_surface = Some(pair);
    }

    unsafe fn drain_broadcast_while_replay_busy<G: GlBackend>(
        &mut self,
        gl: &G,
        broadcast: Option<&BroadcastSink>,
        plan: CapturePlan,
        copying_started: Instant,
    ) {
        let Some(bc) = broadcast else {
            return;
        };
        // Replay CPU buffer pool is temporarily busy. Retain completed GPU slots
        // until a CPU buffer returns, while delivering each signaled slot to
        // broadcast at most once.
        for pending_slot in self.pending.iter_mut() {
            if pending_slot.broadcast_sent {
                continue;
            }
            let sync_res = gl.client_wait_sync(
                pending_slot.fence,
                SyncWait {
                    flags: 0,
                    timeout: 0,
                },
            );
            if sync_res != glow::ALREADY_SIGNALED && sync_res != glow::CONDITION_SATISFIED {
                break;
            }
            pending_slot.broadcast_sent = true;
            let meta = BroadcastFrameMeta {
                size: plan.size,
                bytes: plan.bytes,
                at: pending_slot.at,
            };
            read_pbo_into_broadcast(gl, pending_slot.buffer, bc, meta);
            if copying_started.elapsed() >= Duration::from_millis(4) {
                break;
            }
        }
    }

    unsafe fn drain_replay_front_slot<G: GlBackend>(
        &mut self,
        gl: &G,
        runtime: &RuntimeView,
        broadcast: Option<&BroadcastSink>,
        plan: CapturePlan,
    ) -> DrainOutcome {
        let Some(mut rgba) = runtime.queue.buffer(plan.generation) else {
            return DrainOutcome::ReplayBusy;
        };
        let slot = self.pending.pop_front().unwrap();
        debug_assert_eq!(rgba.len(), plan.bytes);
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(slot.buffer));
        gl.get_buffer_sub_data(
            BufferReadRange {
                target: glow::PIXEL_PACK_BUFFER,
                offset: 0,
            },
            &mut rgba,
        );
        let shared = runtime.queue.share_buffer(plan.generation, rgba);
        if !slot.broadcast_sent {
            forward_shared_to_broadcast(broadcast, &shared, plan.size, slot.at);
        }
        submit_replay_frame(runtime, shared, plan, slot.at);
        gl.delete_sync(slot.fence);
        self.free.push(slot.buffer);
        DrainOutcome::Continue
    }

    unsafe fn drain_broadcast_front_slot<G: GlBackend>(
        &mut self,
        gl: &G,
        broadcast: Option<&BroadcastSink>,
        plan: CapturePlan,
    ) {
        let slot = self.pending.pop_front().unwrap();
        if !slot.broadcast_sent {
            if let Some(bc) = broadcast {
                let meta = BroadcastFrameMeta {
                    size: plan.size,
                    bytes: plan.bytes,
                    at: slot.at,
                };
                read_pbo_into_broadcast(gl, slot.buffer, bc, meta);
            }
        }
        gl.delete_sync(slot.fence);
        self.free.push(slot.buffer);
    }

    unsafe fn drain_one_slot<G: GlBackend>(
        &mut self,
        gl: &G,
        running_replay: Option<&RuntimeView>,
        broadcast: Option<&BroadcastSink>,
        plan: CapturePlan,
    ) -> DrainOutcome {
        let Some(front_slot) = self.pending.front() else {
            return DrainOutcome::Stop;
        };
        if running_replay.is_some() && front_slot.generation != Some(plan.generation) {
            let stale = self.pending.pop_front().unwrap();
            gl.delete_sync(stale.fence);
            self.free.push(stale.buffer);
            return DrainOutcome::Continue;
        }
        if !check_front_fence_ready(gl, front_slot.fence, running_replay) {
            return DrainOutcome::Stop;
        }
        if let Some(runtime) = running_replay {
            self.drain_replay_front_slot(gl, runtime, broadcast, plan)
        } else {
            self.drain_broadcast_front_slot(gl, broadcast, plan);
            DrainOutcome::Continue
        }
    }

    unsafe fn drain_completed_slots<G: GlBackend>(
        &mut self,
        gl: &G,
        running_replay: Option<&RuntimeView>,
        broadcast: Option<&BroadcastSink>,
        plan: CapturePlan,
    ) {
        // Drain a small bounded batch so readback can catch up after a stall.
        // Never wait on a fence or discard a completed frame merely because the
        // encoder/CPU pool is busy.
        let copying_started = Instant::now();
        for _ in 0..4 {
            match self.drain_one_slot(gl, running_replay, broadcast, plan) {
                DrainOutcome::Continue => {}
                DrainOutcome::Stop => break,
                DrainOutcome::ReplayBusy => {
                    self.drain_broadcast_while_replay_busy(gl, broadcast, plan, copying_started);
                    break;
                }
            }
            if copying_started.elapsed() >= Duration::from_millis(4) {
                break;
            }
        }
    }

    unsafe fn acquire_pbo_buffer<G: GlBackend>(
        &mut self,
        gl: &G,
        running_replay: Option<&RuntimeView>,
        plan: CapturePlan,
    ) -> Option<glow::Buffer> {
        if let Some(buffer) = self.free.pop() {
            return Some(buffer);
        }
        if self.pending.len() >= plan.slots {
            return None;
        }
        let buffer = match gl.create_buffer() {
            Ok(buffer) => buffer,
            Err(error) => {
                stop_replay_with_error(
                    running_replay,
                    format!("Replay stopped: cannot create GPU work buffer: {error}"),
                );
                return None;
            }
        };
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(buffer));
        gl.buffer_data_size(BufferAllocSpec {
            target: glow::PIXEL_PACK_BUFFER,
            size: plan.bytes as i32,
            usage: glow::STREAM_READ,
        });
        let error = gl.get_error();
        if error == glow::NO_ERROR {
            return Some(buffer);
        }
        gl.delete_buffer(buffer);
        stop_replay_with_error(
            running_replay,
            format!("Replay stopped: cannot allocate GPU work buffer (GL {error:#x})"),
        );
        None
    }

    unsafe fn ensure_downscale_fbo<G: GlBackend>(
        &mut self,
        gl: &G,
        target_size: FrameSize,
        saved: SavedFboBindings,
    ) {
        let pair = (target_size.width, target_size.height);
        if self.downscale_size == pair && self.downscale_fbo.is_some() {
            return;
        }
        if let Some(fbo) = self.downscale_fbo.take() {
            gl.delete_framebuffer(fbo);
        }
        if let Some(tex) = self.downscale_tex.take() {
            gl.delete_texture(tex);
        }
        self.downscale_size = (0, 0);
        let old_tex = tex_from_param(gl.get_parameter_i32(glow::TEXTURE_BINDING_2D));
        if let Ok(tex) = gl.create_texture() {
            configure_downscale_texture(gl, tex, target_size);
            if let Some(fbo) = attach_and_check_fbo(gl, tex, saved) {
                self.downscale_fbo = Some(fbo);
                self.downscale_tex = Some(tex);
                self.downscale_size = pair;
            }
        }
        gl.bind_texture(glow::TEXTURE_2D, old_tex);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, saved.read);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, saved.draw);
    }

    unsafe fn issue_downscaled_read<G: GlBackend>(
        &mut self,
        gl: &G,
        area: RenderedArea,
        target_size: FrameSize,
    ) -> bool {
        let saved = SavedFboBindings {
            read: fbo_from_param(gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING)),
            draw: fbo_from_param(gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING)),
        };
        self.ensure_downscale_fbo(gl, target_size, saved);
        let Some(target_fbo) = self.downscale_fbo else {
            return false;
        };
        blit_and_read_fbo(
            gl,
            target_fbo,
            BlitReadSpec {
                area,
                target_size,
                saved,
            },
        );
        true
    }

    unsafe fn issue_pixel_read<G: GlBackend>(
        &mut self,
        gl: &G,
        area: RenderedArea,
        target_size: FrameSize,
    ) -> bool {
        if target_size.width != area.width || target_size.height != area.height {
            return self.issue_downscaled_read(gl, area, target_size);
        }
        gl.read_pixels_to_pbo(ReadRect {
            x: area.x as i32,
            y: area.y as i32,
            width: area.width as i32,
            height: area.height as i32,
        });
        true
    }

    unsafe fn enqueue_fenced_slot<G: GlBackend>(
        &mut self,
        gl: &G,
        buffer: glow::Buffer,
        running_replay: Option<&RuntimeView>,
        meta: SlotMeta,
    ) {
        let spec = FenceSpec {
            condition: glow::SYNC_GPU_COMMANDS_COMPLETE,
            flags: 0,
        };
        match gl.fence_sync(spec) {
            Ok(fence) => {
                self.pending.push_back(Slot {
                    buffer,
                    fence,
                    at: meta.at,
                    generation: running_replay.map(|_| meta.generation),
                    broadcast_sent: false,
                });
                self.last_at = meta.at;
            }
            Err(e) => {
                gl.delete_buffer(buffer);
                stop_replay_with_error(running_replay, format!("Replay stopped: {e}"));
            }
        }
    }

    unsafe fn issue_frame_readback<G: GlBackend>(
        &mut self,
        gl: &G,
        running_replay: Option<&RuntimeView>,
        broadcast: Option<&BroadcastSink>,
        spec: ReadbackIssueSpec,
    ) {
        self.last_at = spec.at;
        if let Some(runtime) = running_replay {
            runtime.shared.captured_at.store(spec.at, Ordering::Relaxed);
        }
        let Some(buffer) = self.acquire_pbo_buffer(gl, running_replay, spec.plan) else {
            record_frame_drop(running_replay, broadcast);
            return;
        };
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(buffer));
        if !self.issue_pixel_read(gl, spec.area, spec.plan.size) {
            self.free.push(buffer);
            record_frame_drop(running_replay, broadcast);
            return;
        }
        let meta = SlotMeta {
            at: spec.at,
            generation: spec.plan.generation,
        };
        self.enqueue_fenced_slot(gl, buffer, running_replay, meta);
    }

    unsafe fn run_readback_pass<G: GlBackend>(
        &mut self,
        gl: &G,
        running_replay: Option<&RuntimeView>,
        broadcast: Option<&BroadcastSink>,
        pass: ReadbackPass,
    ) {
        set_pack_defaults(gl);
        self.drain_completed_slots(gl, running_replay, broadcast, pass.plan);
        let stop_flag = running_replay.is_some_and(|r| r.shared.stop.load(Ordering::Relaxed));
        if !stop_flag && pass.should_capture {
            let spec = ReadbackIssueSpec {
                area: pass.request.area,
                at: pass.request.at,
                plan: pass.plan,
            };
            self.issue_frame_readback(gl, running_replay, broadcast, spec);
        }
        if let Some(r) = running_replay {
            r.shared
                .gpu_pending
                .store(self.pending.len(), Ordering::Relaxed);
        }
        restore_pack_defaults(gl);
    }

    pub(crate) fn capture_with<G: GlBackend>(
        &mut self,
        gl: &G,
        runtime: Option<&RuntimeView>,
        broadcast: Option<&BroadcastSink>,
        request: CaptureRequest,
    ) {
        let running_replay = runtime.filter(|r| !r.shared.stop.load(Ordering::Acquire));
        if running_replay.is_none() && broadcast.is_none() {
            self.destroy_with(gl);
            return;
        }
        self.sync_active_runtime(gl, running_replay);
        let Some(plan) = self.prepare_capture_plan(gl, running_replay, request) else {
            return;
        };
        let stop_before = running_replay.is_some_and(|r| r.shared.stop.load(Ordering::Relaxed));
        let should_capture = !stop_before && self.should_capture(request.at);
        if self.pending.is_empty() && !should_capture {
            if let Some(r) = running_replay {
                r.shared.gpu_pending.store(0, Ordering::Relaxed);
            }
            return;
        }
        let pass = ReadbackPass {
            request,
            plan,
            should_capture,
        };
        unsafe {
            self.run_readback_pass(gl, running_replay, broadcast, pass);
        }
    }
}

fn build_blit_spec(area: RenderedArea, target_size: FrameSize) -> BlitSpec {
    BlitSpec {
        src: RectI32 {
            x0: area.x as i32,
            y0: area.y as i32,
            x1: (area.x + area.width) as i32,
            y1: (area.y + area.height) as i32,
        },
        dst: RectI32 {
            x0: 0,
            y0: 0,
            x1: target_size.width as i32,
            y1: target_size.height as i32,
        },
        mask: glow::COLOR_BUFFER_BIT,
        filter: glow::LINEAR,
    }
}

unsafe fn blit_and_read_fbo<G: GlBackend>(
    gl: &G,
    target_fbo: glow::Framebuffer,
    spec: BlitReadSpec,
) {
    let scissor_enabled = gl.is_enabled(glow::SCISSOR_TEST);
    if scissor_enabled {
        gl.disable(glow::SCISSOR_TEST);
    }
    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, spec.saved.draw);
    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(target_fbo));
    gl.blit_framebuffer(build_blit_spec(spec.area, spec.target_size));
    if scissor_enabled {
        gl.enable(glow::SCISSOR_TEST);
    }
    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(target_fbo));
    gl.read_pixels_to_pbo(ReadRect {
        x: 0,
        y: 0,
        width: spec.target_size.width as i32,
        height: spec.target_size.height as i32,
    });
    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, spec.saved.read);
    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, spec.saved.draw);
}

fn submit_replay_frame(
    runtime: &RuntimeView,
    shared: super::SharedFrameBytes,
    plan: CapturePlan,
    at: i64,
) {
    let frame = VideoFrame {
        rgba: shared,
        width: plan.size.width,
        height: plan.size.height,
        at,
        generation: plan.generation,
    };
    if let Err(error) = runtime.queue.submit(frame) {
        runtime
            .queue
            .recycle(plan.generation, error.into_inner().rgba);
        runtime.shared.video_dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn forward_shared_to_broadcast(
    broadcast: Option<&BroadcastSink>,
    shared: &super::SharedFrameBytes,
    size: FrameSize,
    at: i64,
) {
    let Some(bc) = broadcast else {
        return;
    };
    let frame = VideoFrame {
        rgba: shared.clone(),
        width: size.width,
        height: size.height,
        at,
        generation: 0,
    };
    if bc.tx.try_send(frame).is_err() {
        bc.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe fn check_front_fence_ready<G: GlBackend>(
    gl: &G,
    fence: SlotFence,
    running_replay: Option<&RuntimeView>,
) -> bool {
    let result = gl.client_wait_sync(
        fence,
        SyncWait {
            flags: 0,
            timeout: 0,
        },
    );
    if result == glow::WAIT_FAILED {
        stop_replay_with_error(
            running_replay,
            "Replay stopped: GPU readback fence failed".to_string(),
        );
        return false;
    }
    result == glow::ALREADY_SIGNALED || result == glow::CONDITION_SATISFIED
}

fn stop_replay_with_error(running_replay: Option<&RuntimeView>, message: String) {
    if let Some(r) = running_replay {
        r.shared.message(message);
        r.shared.stop.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
pub struct RuntimeView {
    queue: std::sync::Arc<super::queue::WorkQueue>,
    shared: std::sync::Arc<super::Shared>,
    config: std::sync::Arc<super::config::ReplayConfig>,
}
impl RuntimeView {
    pub fn new(runtime: &Runtime) -> Self {
        Self {
            queue: runtime.queue.clone(),
            shared: runtime.shared.clone(),
            config: runtime.config.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observe(
        readback: &mut Readback,
        (width, height): (u32, u32),
        at: i64,
        now: i64,
    ) -> Option<bool> {
        readback.observe_surface(SurfaceObservation {
            size: FrameSize { width, height },
            at,
            now,
        })
    }

    fn started() -> Readback {
        let mut readback = Readback::default();
        assert_eq!(observe(&mut readback, (1920, 1080), 10_000_000, 0), None);
        assert_eq!(
            observe(&mut readback, (1920, 1080), 10_300_000, 300_000),
            Some(true)
        );
        readback.last_at = 10_300_000;
        readback
    }

    #[test]
    fn late_frames_and_missing_timestamps_do_not_invalidate_recording() {
        let mut readback = started();
        // A late frame used to trip the 250 ms clock-reset heuristic before
        // the existing duplicate/out-of-order timestamp check could reject it.
        for at in [10_316_667, 9_000_000, 10_300_000, 0, 10_350_000] {
            assert_eq!(
                observe(&mut readback, (1920, 1080), at, 400_000),
                if at > 0 { Some(false) } else { None }
            );
        }
        assert_eq!(readback.last_at, 10_300_000);
    }

    #[test]
    fn minimized_and_transient_sizes_preserve_committed_surface() {
        let mut readback = started();
        for size in [(0, 0), (1920, 0), (0, 1080), (1919, 1080)] {
            assert_eq!(observe(&mut readback, size, 11_000_000, 1_000_000), None);
            assert_eq!(readback.surface.size, (1920, 1080));
            assert_eq!(
                observe(&mut readback, (1920, 1080), 11_010_000, 1_010_000),
                Some(false)
            );
        }
        assert_eq!(observe(&mut readback, (0, 0), 12_000_000, 2_000_000), None);
        assert_eq!(
            observe(&mut readback, (1920, 1080), 20_000_000, 10_000_000),
            Some(false)
        );
    }

    #[test]
    fn actual_resize_commits_once_after_stable_dimensions() {
        let mut readback = started();
        assert_eq!(
            observe(&mut readback, (1280, 720), 11_000_000, 1_000_000),
            None
        );
        assert_eq!(
            observe(&mut readback, (1281, 720), 11_200_000, 1_200_000),
            None
        );
        assert_eq!(
            observe(&mut readback, (1280, 720), 11_400_000, 1_400_000),
            None
        );
        assert_eq!(
            observe(&mut readback, (1280, 720), 11_699_999, 1_699_999),
            None
        );
        assert_eq!(readback.surface.size, (1920, 1080));
        assert_eq!(
            observe(&mut readback, (1280, 720), 11_700_000, 1_700_000),
            Some(true)
        );
        assert_eq!(
            observe(&mut readback, (1280, 720), 11_720_000, 1_720_000),
            Some(false)
        );
        assert_eq!(readback.surface.size, (1280, 720));
    }

    #[test]
    fn ten_minutes_of_stalls_and_transient_inputs_retain_a_full_history() {
        use crate::replay::{
            config::{QueuePlan, Rate},
            queue::{PoolRequest, WorkQueue},
            ring::{ClipWindow, Encoded, History},
            worker::VideoSchedule,
        };
        use std::sync::atomic::{AtomicBool, AtomicU64};
        use std::time::Duration;

        let mut readback = started();
        let epoch = 11_000_000;
        let rate = Rate::from_fps(60);
        let generation = AtomicU64::new(1);
        let queue = WorkQueue::new();
        let request = PoolRequest {
            generation: 1,
            // Tiny stand-in image storage; exercise the real FIFO and history
            // without a GL context, VAAPI encoder, display or capture device.
            plan: QueuePlan {
                slots: 4,
                frame_bytes: 16,
                queue_bytes: 128,
                overhead: 128,
            },
        };
        assert!(queue
            .prepare(request, &generation, &AtomicBool::new(false))
            .unwrap());
        let mut history = History::new(300);
        let mut schedule = VideoSchedule::new(epoch);
        let mut dropped = 0;
        for tick in 0..36_000 {
            let now = epoch + rate.us(tick);
            let size = match tick % 600 {
                1 => (0, 0),
                2 => (1919, 1080),
                _ => (1920, 1080),
            };
            let at = if tick % 600 == 3 {
                now - 1_000_000
            } else {
                now
            };
            let observed = observe(&mut readback, size, at, now);
            assert_ne!(
                observed,
                Some(true),
                "Transient input reset recording at tick {tick}"
            );
            if observed == Some(false) && at > readback.last_at {
                readback.last_at = at;
                if let Some(rgba) = queue.buffer(1) {
                    queue
                        .submit(VideoFrame {
                            rgba: queue.share_buffer(1, rgba),
                            width: 2,
                            height: 2,
                            at,
                            generation: 1,
                        })
                        .unwrap();
                } else {
                    dropped += 1;
                }
            }
            // A one-second encoder stall every two seconds exceeds this tiny
            // pool. It must drop only new arrivals, never already saved history.
            if tick % 120 < 60 {
                continue;
            }
            while let Some(frame) = queue.receive(Duration::ZERO) {
                let output = schedule.accept(frame.at).unwrap();
                for (pts, key) in output.all_frames() {
                    for video in [true, false] {
                        let mut packet = ffmpeg_next::Packet::copy(&[0; 16]);
                        packet.set_pts(Some(pts));
                        packet.set_dts(Some(pts));
                        packet.set_duration(rate.us(1));
                        if video && key {
                            packet.set_flags(ffmpeg_next::packet::Flags::KEY);
                        }
                        history.push(Encoded::new(packet, video), 64 * 1024 * 1024);
                    }
                }
                queue.recycle(1, frame.rgba);
            }
        }
        assert!(
            dropped > 10_000,
            "The fixture did not stress queue saturation"
        );
        assert!(history.duration() > 297. && history.duration() <= 300.);
        let clip = history
            .clip(ClipWindow {
                seconds: 300,
                requested_end: epoch + 600_000_000,
            })
            .unwrap();
        assert!(clip[0].key);
        assert!(clip.last().unwrap().end - clip[0].start > 297_000_000);
    }

    #[test]
    fn target_capture_dimensions_scales_down_4k_and_preserves_1080p() {
        let dims = |width, height| {
            let out = target_capture_dimensions(FrameSize { width, height });
            (out.width, out.height)
        };
        assert_eq!(dims(0, 0), (0, 0));
        assert_eq!(dims(1920, 1080), (1920, 1080));
        assert_eq!(dims(1280, 720), (1280, 720));
        assert_eq!(dims(3840, 2160), (1920, 1080));
        assert_eq!(dims(2560, 1440), (1920, 1080));
        let (uw_w, uw_h) = dims(3440, 1440);
        assert_eq!(uw_w, 1920);
        assert_eq!(uw_h % 2, 0);
        assert!(uw_h <= 1080);
    }

    #[test]
    fn should_capture_throttles_120fps_input_to_clean_60fps() {
        let mut readback = Readback::default();
        // Frame interval at 120 FPS is ~8,333.3 us
        let frame_interval_120 = 8_333i64;
        let mut t = 10_000_000i64;

        // First frame (initial state, last_at is 0) should be captured
        assert!(readback.should_capture(t));
        readback.last_at = t;

        // Frame 1 (+8.33ms) must be dropped
        t += frame_interval_120;
        assert!(!readback.should_capture(t));

        // Frame 2 (+16.67ms total) must be captured
        t += frame_interval_120;
        assert!(readback.should_capture(t));
        readback.last_at = t;

        // Frame 3 (+8.33ms) must be dropped
        t += frame_interval_120;
        assert!(!readback.should_capture(t));

        // Frame 4 (+16.67ms total) must be captured
        t += frame_interval_120;
        assert!(readback.should_capture(t));
        readback.last_at = t;

        // Out-of-order or duplicate timestamp must be rejected
        assert!(!readback.should_capture(t));
        assert!(!readback.should_capture(t - 1_000));
    }

    #[test]
    fn should_capture_maintains_target_rate_across_common_refresh_rates_and_stalls() {
        for (hz, min_expected, max_expected) in [
            (59.94_f64, 598usize, 601usize),
            (60.0, 599, 601),
            (65.0, 599, 601),
            (75.0, 599, 601),
            (90.0, 599, 601),
            (120.0, 599, 601),
            (144.0, 599, 601),
        ] {
            let readback = Readback::default();
            let total_frames = (10.0 * hz).round() as usize;
            let epoch = 10_000_000i64;
            let mut accepted = 0usize;
            for i in 0..total_frames {
                let at = epoch + ((i as f64) * 1_000_000.0 / hz).round() as i64;
                if readback.should_capture(at) {
                    accepted += 1;
                }
            }
            assert!(
                (min_expected..=max_expected).contains(&accepted),
                "At {hz} Hz over 10s, expected {min_expected}..={max_expected} captures, got {accepted}"
            );
        }

        // Jitter around 60 Hz (+/- 2.5 ms) must still accept every frame without drops.
        let jittered = Readback::default();
        let epoch = 20_000_000i64;
        let mut accepted_jitter = 0usize;
        for i in 0..600 {
            let offset = if i == 0 {
                0
            } else if i % 2 == 0 {
                2_500
            } else {
                -2_500
            };
            let at = epoch + (i as i64 * 1_000_000) / 60 + offset;
            if jittered.should_capture(at) {
                accepted_jitter += 1;
            }
        }
        assert_eq!(accepted_jitter, 600);

        // Long stall (> 100 ms) must re-anchor cleanly without a catch-up burst
        // that accepts back-to-back 144 Hz frames.
        let stalled = Readback::default();
        assert!(stalled.should_capture(30_000_000));
        assert!(stalled.should_capture(30_500_000)); // 500ms stall -> accepted immediately
        assert!(!stalled.should_capture(30_506_944)); // +6.94ms (144 Hz next frame) -> throttled
        assert!(stalled.should_capture(30_513_889)); // +13.89ms -> accepted
    }

    struct MockGl {
        read_fbo: Cell<u32>,
        draw_fbo: Cell<u32>,
        tex_2d: Cell<u32>,
        pack_buffer: Cell<u32>,
        pack_alignment: Cell<i32>,
        pack_row_length: Cell<i32>,
        pack_skip_rows: Cell<i32>,
        pack_skip_pixels: Cell<i32>,
        scissor_enabled: Cell<bool>,
        next_id: Cell<u32>,
        next_fence_id: Cell<u64>,
        fbo_status: Cell<u32>,
        fail_create_fbo: Cell<bool>,
        fail_create_tex: Cell<bool>,
        next_pixel_byte: Cell<u8>,
        last_blit_src_fbo: Cell<u32>,
        last_read_pixels_fbo: Cell<u32>,
        buffers: std::cell::RefCell<std::collections::HashMap<u32, Vec<u8>>>,
        textures: std::cell::RefCell<std::collections::HashSet<u32>>,
        fbos: std::cell::RefCell<std::collections::HashSet<u32>>,
        fences: std::cell::RefCell<std::collections::HashMap<u64, u32>>,
        default_fence_state: Cell<u32>,
        gl_calls: Cell<usize>,
        get_param_calls: Cell<usize>,
    }

    impl Default for MockGl {
        fn default() -> Self {
            Self {
                read_fbo: Cell::new(0),
                draw_fbo: Cell::new(0),
                tex_2d: Cell::new(0),
                pack_buffer: Cell::new(0),
                pack_alignment: Cell::new(4),
                pack_row_length: Cell::new(0),
                pack_skip_rows: Cell::new(0),
                pack_skip_pixels: Cell::new(0),
                scissor_enabled: Cell::new(false),
                next_id: Cell::new(100),
                next_fence_id: Cell::new(1),
                fbo_status: Cell::new(glow::FRAMEBUFFER_COMPLETE),
                fail_create_fbo: Cell::new(false),
                fail_create_tex: Cell::new(false),
                next_pixel_byte: Cell::new(0x11),
                last_blit_src_fbo: Cell::new(0),
                last_read_pixels_fbo: Cell::new(0),
                buffers: Default::default(),
                textures: Default::default(),
                fbos: Default::default(),
                fences: Default::default(),
                default_fence_state: Cell::new(glow::ALREADY_SIGNALED),
                gl_calls: Cell::new(0),
                get_param_calls: Cell::new(0),
            }
        }
    }

    impl MockGl {
        fn alloc_id(&self) -> std::num::NonZeroU32 {
            let id = self.next_id.get();
            self.next_id.set(id + 1);
            std::num::NonZeroU32::new(id).unwrap()
        }

        fn bump(&self) {
            self.gl_calls.set(self.gl_calls.get() + 1);
        }
    }

    unsafe impl GlBackend for MockGl {
        unsafe fn delete_sync(&self, fence: SlotFence) {
            self.bump();
            if let SlotFence::Mock(id) = fence {
                self.fences.borrow_mut().remove(&id);
            }
        }
        unsafe fn delete_buffer(&self, buffer: glow::Buffer) {
            self.bump();
            let id = buffer.0.get();
            self.buffers.borrow_mut().remove(&id);
            if self.pack_buffer.get() == id {
                self.pack_buffer.set(0);
            }
        }
        unsafe fn delete_framebuffer(&self, fbo: glow::Framebuffer) {
            self.bump();
            let id = fbo.0.get();
            self.fbos.borrow_mut().remove(&id);
            if self.read_fbo.get() == id {
                self.read_fbo.set(0);
            }
            if self.draw_fbo.get() == id {
                self.draw_fbo.set(0);
            }
        }
        unsafe fn delete_texture(&self, tex: glow::Texture) {
            self.bump();
            let id = tex.0.get();
            self.textures.borrow_mut().remove(&id);
            if self.tex_2d.get() == id {
                self.tex_2d.set(0);
            }
        }
        unsafe fn get_parameter_i32(&self, parameter: u32) -> i32 {
            self.bump();
            self.get_param_calls.set(self.get_param_calls.get() + 1);
            match parameter {
                glow::READ_FRAMEBUFFER_BINDING => self.read_fbo.get() as i32,
                glow::DRAW_FRAMEBUFFER_BINDING => self.draw_fbo.get() as i32,
                glow::TEXTURE_BINDING_2D => self.tex_2d.get() as i32,
                glow::PIXEL_PACK_BUFFER_BINDING => self.pack_buffer.get() as i32,
                glow::PACK_ALIGNMENT => self.pack_alignment.get(),
                glow::PACK_ROW_LENGTH => self.pack_row_length.get(),
                glow::PACK_SKIP_ROWS => self.pack_skip_rows.get(),
                glow::PACK_SKIP_PIXELS => self.pack_skip_pixels.get(),
                _ => 0,
            }
        }
        unsafe fn pixel_store_i32(&self, param: PixelStoreParam) {
            self.bump();
            match param.parameter {
                glow::PACK_ALIGNMENT => self.pack_alignment.set(param.value),
                glow::PACK_ROW_LENGTH => self.pack_row_length.set(param.value),
                glow::PACK_SKIP_ROWS => self.pack_skip_rows.set(param.value),
                glow::PACK_SKIP_PIXELS => self.pack_skip_pixels.set(param.value),
                _ => {}
            }
        }
        unsafe fn client_wait_sync(&self, fence: SlotFence, _wait: SyncWait) -> u32 {
            self.bump();
            match fence {
                SlotFence::Mock(id) => self
                    .fences
                    .borrow()
                    .get(&id)
                    .copied()
                    .unwrap_or(glow::WAIT_FAILED),
                SlotFence::Gl(_) => glow::WAIT_FAILED,
            }
        }
        unsafe fn bind_buffer(&self, target: u32, buffer: Option<glow::Buffer>) {
            self.bump();
            if target == glow::PIXEL_PACK_BUFFER {
                self.pack_buffer.set(buffer.map_or(0, |b| b.0.get()));
            }
        }
        unsafe fn get_buffer_sub_data(&self, range: BufferReadRange, dst: &mut [u8]) {
            self.bump();
            if range.target == glow::PIXEL_PACK_BUFFER {
                let bound = self.pack_buffer.get();
                let buffers = self.buffers.borrow();
                if let Some(src) = buffers.get(&bound) {
                    let start = range.offset as usize;
                    dst.copy_from_slice(&src[start..start + dst.len()]);
                }
            }
        }
        unsafe fn create_buffer(&self) -> Result<glow::Buffer, String> {
            self.bump();
            let id = self.alloc_id();
            self.buffers.borrow_mut().insert(id.get(), Vec::new());
            Ok(glow::NativeBuffer(id))
        }
        unsafe fn buffer_data_size(&self, spec: BufferAllocSpec) {
            self.bump();
            if spec.target == glow::PIXEL_PACK_BUFFER {
                let bound = self.pack_buffer.get();
                if let Some(buf) = self.buffers.borrow_mut().get_mut(&bound) {
                    buf.resize(spec.size.max(0) as usize, 0);
                }
            }
        }
        unsafe fn get_error(&self) -> u32 {
            self.bump();
            glow::NO_ERROR
        }
        unsafe fn create_texture(&self) -> Result<glow::Texture, String> {
            self.bump();
            if self.fail_create_tex.get() {
                return Err("mock texture alloc failed".into());
            }
            let id = self.alloc_id();
            self.textures.borrow_mut().insert(id.get());
            Ok(glow::NativeTexture(id))
        }
        unsafe fn bind_texture(&self, target: u32, texture: Option<glow::Texture>) {
            self.bump();
            if target == glow::TEXTURE_2D {
                self.tex_2d.set(texture.map_or(0, |t| t.0.get()));
            }
        }
        unsafe fn tex_image_2d_empty(&self, _size: FrameSize) {
            self.bump();
        }
        unsafe fn tex_parameter_i32(&self, _param: TexParam) {
            self.bump();
        }
        unsafe fn create_framebuffer(&self) -> Result<glow::Framebuffer, String> {
            self.bump();
            if self.fail_create_fbo.get() {
                return Err("mock fbo alloc failed".into());
            }
            let id = self.alloc_id();
            self.fbos.borrow_mut().insert(id.get());
            Ok(glow::NativeFramebuffer(id))
        }
        unsafe fn bind_framebuffer(&self, target: u32, framebuffer: Option<glow::Framebuffer>) {
            self.bump();
            let id = framebuffer.map_or(0, |f| f.0.get());
            match target {
                glow::FRAMEBUFFER => {
                    self.read_fbo.set(id);
                    self.draw_fbo.set(id);
                }
                glow::READ_FRAMEBUFFER => self.read_fbo.set(id),
                glow::DRAW_FRAMEBUFFER => self.draw_fbo.set(id),
                _ => {}
            }
        }
        unsafe fn framebuffer_texture_2d(&self, _attachment: FboTextureAttachment) {
            self.bump();
        }
        unsafe fn check_framebuffer_status(&self, _target: u32) -> u32 {
            self.bump();
            self.fbo_status.get()
        }
        unsafe fn is_enabled(&self, parameter: u32) -> bool {
            self.bump();
            parameter == glow::SCISSOR_TEST && self.scissor_enabled.get()
        }
        unsafe fn disable(&self, parameter: u32) {
            self.bump();
            if parameter == glow::SCISSOR_TEST {
                self.scissor_enabled.set(false);
            }
        }
        unsafe fn enable(&self, parameter: u32) {
            self.bump();
            if parameter == glow::SCISSOR_TEST {
                self.scissor_enabled.set(true);
            }
        }
        unsafe fn blit_framebuffer(&self, _spec: BlitSpec) {
            self.bump();
            self.last_blit_src_fbo.set(self.read_fbo.get());
        }
        unsafe fn read_pixels_to_pbo(&self, _rect: ReadRect) {
            self.bump();
            self.last_read_pixels_fbo.set(self.read_fbo.get());
            let bound = self.pack_buffer.get();
            let fill = self.next_pixel_byte.get();
            if let Some(buf) = self.buffers.borrow_mut().get_mut(&bound) {
                buf.fill(fill);
            }
        }
        unsafe fn fence_sync(&self, _spec: FenceSpec) -> Result<SlotFence, String> {
            self.bump();
            let id = self.next_fence_id.get();
            self.next_fence_id.set(id + 1);
            self.fences
                .borrow_mut()
                .insert(id, self.default_fence_state.get());
            Ok(SlotFence::Mock(id))
        }
    }

    #[test]
    fn downscale_fbo_init_resize_and_failures_preserve_read_and_draw_fbo_bindings() {
        let gl = MockGl::default();
        gl.read_fbo.set(11);
        gl.draw_fbo.set(22);
        gl.tex_2d.set(33);
        gl.pack_buffer.set(44);
        gl.pack_alignment.set(8);
        gl.pack_row_length.set(64);
        gl.pack_skip_rows.set(2);
        gl.pack_skip_pixels.set(4);
        gl.scissor_enabled.set(true);

        let (bc_tx, _bc_rx) = crossbeam_channel::bounded(4);
        let (free_tx, free_rx) = crossbeam_channel::bounded(4);
        for _ in 0..4 {
            let _ = free_tx.send(Vec::new());
        }
        let bc = BroadcastSink {
            tx: bc_tx,
            free_rx,
            free_tx,
            dropped: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };

        let mut readback = Readback::default();
        // Stabilize 4K surface (downscales 3840x2160 -> 1920x1080)
        readback.surface.size = (1920, 1080);

        let area_4k = RenderedArea {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: area_4k,
                at: 10_000_000,
            },
        );

        assert!(readback.downscale_fbo.is_some());
        assert_eq!(readback.downscale_size, (1920, 1080));
        assert_eq!(gl.last_blit_src_fbo.get(), 22);
        assert_eq!(
            gl.last_read_pixels_fbo.get(),
            readback.downscale_fbo.unwrap().0.get()
        );
        // FBO/texture/scissor bindings must be preserved; pack state resets to canonical GL defaults.
        assert_eq!(gl.read_fbo.get(), 11);
        assert_eq!(gl.draw_fbo.get(), 22);
        assert_eq!(gl.tex_2d.get(), 33);
        assert_eq!(gl.pack_buffer.get(), 0);
        assert_eq!(gl.pack_alignment.get(), 4);
        assert_eq!(gl.pack_row_length.get(), 0);
        assert_eq!(gl.pack_skip_rows.get(), 0);
        assert_eq!(gl.pack_skip_pixels.get(), 0);
        assert!(gl.scissor_enabled.get());

        // Resize to ultrawide 3440x1440 (downscales to 1920x804)
        let first_fbo_id = readback.downscale_fbo.unwrap().0.get();
        let first_tex_id = readback.downscale_tex.unwrap().0.get();
        readback.surface.size = (1920, 804);
        let area_uw = RenderedArea {
            x: 0,
            y: 0,
            width: 3440,
            height: 1440,
        };
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: area_uw,
                at: 10_020_000,
            },
        );
        assert_eq!(readback.downscale_size, (1920, 804));
        assert!(!gl.fbos.borrow().contains(&first_fbo_id));
        assert!(!gl.textures.borrow().contains(&first_tex_id));
        assert_eq!(gl.read_fbo.get(), 11);
        assert_eq!(gl.draw_fbo.get(), 22);
        assert_eq!(gl.tex_2d.get(), 33);
        assert_eq!(gl.pack_buffer.get(), 0);

        // Incomplete FBO path must also restore both READ and DRAW FBO bindings and clean up
        readback.downscale_size = (0, 0);
        gl.fbo_status.set(glow::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
        let dropped_before = bc.dropped.load(Ordering::Relaxed);
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: area_uw,
                at: 10_040_000,
            },
        );
        assert!(readback.downscale_fbo.is_none());
        assert!(readback.downscale_tex.is_none());
        assert!(gl.fbos.borrow().is_empty());
        assert!(gl.textures.borrow().is_empty());
        assert_eq!(bc.dropped.load(Ordering::Relaxed), dropped_before + 1);
        assert_eq!(gl.read_fbo.get(), 11);
        assert_eq!(gl.draw_fbo.get(), 22);
        assert_eq!(gl.tex_2d.get(), 33);
        assert_eq!(gl.pack_buffer.get(), 0);

        // FBO creation failure path must also restore bindings and delete the texture
        gl.fail_create_fbo.set(true);
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: area_uw,
                at: 10_060_000,
            },
        );
        assert!(readback.downscale_fbo.is_none());
        assert!(gl.textures.borrow().is_empty());
        assert_eq!(gl.read_fbo.get(), 11);
        assert_eq!(gl.draw_fbo.get(), 22);
        assert_eq!(gl.tex_2d.get(), 33);
        assert_eq!(gl.pack_buffer.get(), 0);
    }

    #[test]
    fn completed_gpu_frames_are_retained_when_cpu_pool_is_busy_and_not_resent_to_broadcast() {
        use crate::replay::{
            clipboard::Clipboard,
            config::{QueuePlan, ReplayConfig},
            queue::{PoolRequest, WorkQueue},
            Shared, Status,
        };
        use std::sync::{
            atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize},
            Arc, Mutex,
        };
        use std::time::Duration;

        let gl = MockGl::default();
        // Start fences unsignaled so we control when GPU transfers complete
        gl.default_fence_state.set(glow::TIMEOUT_EXPIRED);

        let queue = Arc::new(WorkQueue::new());
        let config = Arc::new(ReplayConfig::default());
        let shared = Arc::new(Shared {
            clipboard: Arc::new(Clipboard::default()),
            generation: AtomicU64::new(0),
            stop: Arc::new(AtomicBool::new(false)),
            audio_dropped: Arc::new(AtomicU64::new(0)),
            video_dropped: AtomicU64::new(0),
            gpu_pending: AtomicUsize::new(0),
            queue_slots: AtomicUsize::new(0),
            queue_bytes: AtomicUsize::new(0),
            staging_bytes: AtomicUsize::new(0),
            captured_at: Default::default(),
            processed_at: Default::default(),
            status: Mutex::new(Status::default()),
            saving_bytes: AtomicUsize::new(0),
            game_volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            scrub_snapshot: Mutex::new(None),
        });
        let runtime = RuntimeView {
            queue: queue.clone(),
            shared: shared.clone(),
            config,
        };

        let area = RenderedArea {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };
        let frame_bytes = 4 * 2 * 4;
        let plan = QueuePlan {
            slots: 2,
            frame_bytes,
            queue_bytes: frame_bytes * 4,
            overhead: frame_bytes * 4,
        };
        assert!(queue
            .prepare(
                PoolRequest {
                    generation: 0,
                    plan,
                },
                &shared.generation,
                &shared.stop
            )
            .unwrap());

        // Exhaust all CPU buffers in the pool to simulate a busy encoder/CPU stall
        let held_cpu_0 = queue.buffer(0).unwrap();
        let held_cpu_1 = queue.buffer(0).unwrap();
        assert!(queue.buffer(0).is_none());

        let (bc_tx, bc_rx) = crossbeam_channel::bounded(8);
        let (bc_free_tx, bc_free_rx) = crossbeam_channel::bounded(8);
        for _ in 0..4 {
            bc_free_tx.send(vec![0u8; frame_bytes]).unwrap();
        }
        let bc = BroadcastSink {
            tx: bc_tx,
            free_rx: bc_free_rx,
            free_tx: bc_free_tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };

        let mut readback = Readback {
            active: Some(Arc::downgrade(&shared)),
            surface: SurfaceState {
                size: (4, 2),
                ..Default::default()
            },
            ..Default::default()
        };

        // Capture frame 1 (0xA1) and frame 2 (0xB2) into GPU PBOs
        gl.next_pixel_byte.set(0xA1);
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_000_000,
            },
        );
        gl.next_pixel_byte.set(0xB2);
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_020_000,
            },
        );
        assert_eq!(readback.pending.len(), 2);

        // Signal both GPU fences while the CPU pool is still completely full
        for status in gl.fences.borrow_mut().values_mut() {
            *status = glow::ALREADY_SIGNALED;
        }

        // Poll drain loop at t = 10_025_000 (not a new capture tick, so only drain runs):
        // Broadcast should receive both frames once, while replay retains both in `pending`
        // without dropping them!
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_025_000,
            },
        );
        assert_eq!(
            shared.video_dropped.load(Ordering::Relaxed),
            0,
            "Signaled GPU slots must not be dropped when CPU pool is temporarily busy"
        );
        assert_eq!(readback.pending.len(), 2);
        let bc_f1 = bc_rx.try_recv().expect("Broadcast should receive frame 1");
        let bc_f2 = bc_rx.try_recv().expect("Broadcast should receive frame 2");
        assert_eq!(bc_f1.rgba[0], 0xA1);
        assert_eq!(bc_f2.rgba[0], 0xB2);
        assert!(bc_rx.try_recv().is_err());

        // Another drain pass while still blocked must NOT resend frames to broadcast
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_030_000,
            },
        );
        assert!(bc_rx.try_recv().is_err());
        assert_eq!(shared.video_dropped.load(Ordering::Relaxed), 0);
        assert_eq!(readback.pending.len(), 2);

        // Now release CPU buffers and verify the retained GPU slots drain in FIFO order
        queue.recycle_raw(0, held_cpu_0);
        queue.recycle_raw(0, held_cpu_1);
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_032_000,
            },
        );
        assert_eq!(readback.pending.len(), 0);
        assert_eq!(shared.video_dropped.load(Ordering::Relaxed), 0);
        assert!(
            bc_rx.try_recv().is_err(),
            "Retained replay slots must not be resent to broadcast when drained"
        );

        let replay_f1 = queue
            .receive(Duration::ZERO)
            .expect("Replay should receive retained frame 1");
        let replay_f2 = queue
            .receive(Duration::ZERO)
            .expect("Replay should receive retained frame 2");
        assert_eq!(replay_f1.at, 10_000_000);
        assert_eq!(replay_f1.rgba[0], 0xA1);
        assert_eq!(replay_f2.at, 10_020_000);
        assert_eq!(replay_f2.rgba[0], 0xB2);
    }

    #[test]
    fn test_shared_frame_bytes_zero_copy_dual_consumer_recycles_on_last_drop() {
        use crate::replay::{
            clipboard::Clipboard,
            config::{QueuePlan, ReplayConfig},
            queue::{PoolRequest, WorkQueue},
            Shared, Status,
        };
        use std::sync::{
            atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize},
            Arc, Mutex,
        };
        use std::time::Duration;

        let gl = MockGl::default();
        let queue = Arc::new(WorkQueue::new());
        let config = Arc::new(ReplayConfig::default());
        let shared = Arc::new(Shared {
            clipboard: Arc::new(Clipboard::default()),
            generation: AtomicU64::new(0),
            stop: Arc::new(AtomicBool::new(false)),
            audio_dropped: Arc::new(AtomicU64::new(0)),
            video_dropped: AtomicU64::new(0),
            gpu_pending: AtomicUsize::new(0),
            queue_slots: AtomicUsize::new(0),
            queue_bytes: AtomicUsize::new(0),
            staging_bytes: AtomicUsize::new(0),
            captured_at: Default::default(),
            processed_at: Default::default(),
            status: Mutex::new(Status::default()),
            saving_bytes: AtomicUsize::new(0),
            game_volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            scrub_snapshot: Mutex::new(None),
        });
        let runtime = RuntimeView {
            queue: queue.clone(),
            shared: shared.clone(),
            config,
        };

        let area = RenderedArea {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };
        let frame_bytes = 4 * 2 * 4;
        let plan = QueuePlan {
            slots: 2,
            frame_bytes,
            queue_bytes: frame_bytes * 4,
            overhead: frame_bytes * 4,
        };
        assert!(queue
            .prepare(
                PoolRequest {
                    generation: 0,
                    plan,
                },
                &shared.generation,
                &shared.stop,
            )
            .unwrap());

        // Hold one of the 2 replay pool slots so exactly 1 slot remains for dual-consumer readback.
        let held_extra = queue.buffer(0).unwrap();

        let (bc_tx, bc_rx) = crossbeam_channel::bounded(4);
        let (bc_free_tx, bc_free_rx) = crossbeam_channel::bounded(4);
        for _ in 0..2 {
            bc_free_tx.send(vec![0u8; frame_bytes]).unwrap();
        }
        let bc = BroadcastSink {
            tx: bc_tx,
            free_rx: bc_free_rx.clone(),
            free_tx: bc_free_tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };

        let mut readback = Readback {
            active: Some(Arc::downgrade(&shared)),
            surface: SurfaceState {
                size: (4, 2),
                ..Default::default()
            },
            ..Default::default()
        };

        // Issue capture at t = 10_000_000, then drain PBO at t = 10_005_000
        gl.next_pixel_byte.set(0x5A);
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_000_000,
            },
        );
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_005_000,
            },
        );

        let replay_frame = queue
            .receive(Duration::ZERO)
            .expect("Replay should receive captured frame");
        let bc_frame = bc_rx
            .try_recv()
            .expect("Broadcast should receive captured frame");

        // Zero-copy proof: exact same slice pointer and untouched broadcast pool!
        let shared_ptr = replay_frame.rgba.as_ptr();
        assert_eq!(shared_ptr, bc_frame.rgba.as_ptr());
        assert_eq!(replay_frame.rgba.strong_count(), 2);
        assert_eq!(&replay_frame.rgba[..], &vec![0x5A; frame_bytes][..]);
        assert_eq!(
            bc_free_rx.len(),
            2,
            "Dual-consumer zero-copy must not checkout or memcpy into broadcast pool buffers"
        );
        assert!(queue.buffer(0).is_none());

        // Dropping the first consumer must NOT return the buffer to the pool yet.
        queue.recycle(replay_frame.generation, replay_frame.rgba);
        assert_eq!(bc_frame.rgba.strong_count(), 1);
        assert!(
            queue.buffer(0).is_none(),
            "Backing Vec<u8> must stay pinned until the final consumer drops its VideoFrame"
        );

        // Dropping the second consumer returns the exact Vec<u8> allocation to Replay's pool.
        drop(bc_frame);
        let recycled = queue
            .buffer(0)
            .expect("Final drop must return the shared Vec<u8> to the replay pool");
        assert_eq!(recycled.as_ptr(), shared_ptr);
        queue.recycle_raw(0, recycled);
        queue.recycle_raw(0, held_extra);

        // Unpooled helper (`SharedFrameBytes::from_vec`) dereferences and drops cleanly.
        let unpooled = crate::replay::SharedFrameBytes::from_vec(vec![1, 2, 3, 4]);
        assert_eq!(unpooled.as_ref(), &[1, 2, 3, 4]);
    }

    #[test]
    fn test_idle_non_scheduled_frame_issues_zero_gl_calls_and_no_pack_queries() {
        let gl = MockGl::default();
        let (bc_tx, bc_rx) = crossbeam_channel::bounded(4);
        let (free_tx, free_rx) = crossbeam_channel::bounded(4);
        for _ in 0..4 {
            free_tx.send(vec![0u8; 4 * 2 * 4]).unwrap();
        }
        let bc = BroadcastSink {
            tx: bc_tx,
            free_rx,
            free_tx,
            dropped: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };

        let mut readback = Readback::default();
        readback.surface.size = (4, 2);
        let area = RenderedArea {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };

        // Scheduled native-size capture must issue zero gl.get_parameter_i32 pack round-trips.
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_000_000,
            },
        );
        assert_eq!(
            gl.get_param_calls.get(),
            0,
            "Native-size capture_with must not call gl.get_parameter_i32"
        );
        assert_eq!(readback.pending.len(), 1);

        // Drain the pending PBO on a non-scheduled intermediate frame (+4ms).
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_004_000,
            },
        );
        assert_eq!(readback.pending.len(), 0);
        assert!(bc_rx.try_recv().is_ok());

        // Subsequent non-scheduled frame (+8ms at 240Hz) with no pending PBOs must issue ZERO GL calls.
        gl.gl_calls.set(0);
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area,
                at: 10_008_000,
            },
        );
        assert_eq!(
            gl.gl_calls.get(),
            0,
            "Idle non-scheduled frame must early-out before issuing any GL calls"
        );
    }

    #[test]
    fn pausing_replay_during_roll_preserves_generation_and_isolates_broadcast_frames() {
        use crate::replay::{
            clipboard::Clipboard,
            config::{QueuePlan, ReplayConfig},
            queue::{PoolRequest, WorkQueue},
            Shared, Status,
        };
        use std::sync::{
            atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize},
            Arc, Mutex,
        };
        use std::time::Duration;

        let gl = MockGl::default();
        let queue = Arc::new(WorkQueue::new());
        let config = Arc::new(ReplayConfig::default());
        let shared = Arc::new(Shared {
            clipboard: Arc::new(Clipboard::default()),
            generation: AtomicU64::new(1),
            stop: Arc::new(AtomicBool::new(false)),
            audio_dropped: Arc::new(AtomicU64::new(0)),
            video_dropped: AtomicU64::new(0),
            gpu_pending: AtomicUsize::new(0),
            queue_slots: AtomicUsize::new(0),
            queue_bytes: AtomicUsize::new(0),
            staging_bytes: AtomicUsize::new(0),
            captured_at: Default::default(),
            processed_at: Default::default(),
            status: Mutex::new(Status::default()),
            saving_bytes: AtomicUsize::new(0),
            game_volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            scrub_snapshot: Mutex::new(None),
        });
        let runtime = RuntimeView {
            queue: queue.clone(),
            shared: shared.clone(),
            config,
        };

        let live_area = RenderedArea {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let outro_area = RenderedArea {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };
        let live_bytes = 4 * 4 * 4;
        let plan = QueuePlan {
            slots: 4,
            frame_bytes: live_bytes,
            queue_bytes: live_bytes * 8,
            overhead: live_bytes * 8,
        };
        assert!(queue
            .prepare(
                PoolRequest {
                    generation: 1,
                    plan,
                },
                &shared.generation,
                &shared.stop
            )
            .unwrap());

        let (bc_tx, bc_rx) = crossbeam_channel::bounded(8);
        let (bc_free_tx, bc_free_rx) = crossbeam_channel::bounded(8);
        for _ in 0..4 {
            bc_free_tx.send(vec![0u8; live_bytes]).unwrap();
        }
        let bc = BroadcastSink {
            tx: bc_tx,
            free_rx: bc_free_rx,
            free_tx: bc_free_tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };

        let mut readback = Readback {
            active: Some(Arc::downgrade(&shared)),
            surface: SurfaceState {
                size: (4, 4),
                ..Default::default()
            },
            replay_surface: Some((4, 4)),
            requested: Some(1),
            ..Default::default()
        };

        // 1. Capture a live gameplay frame (4x4) with Replay + Broadcast active.
        gl.next_pixel_byte.set(0x11);
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area: live_area,
                at: 10_000_000,
            },
        );
        assert_eq!(shared.gpu_pending.load(Ordering::Relaxed), 1);

        // 2. Outro starts with different dimensions (4x2, analogous to 1920x1080 -> 1920x1072).
        //    Replay is paused (`runtime = None`) while Broadcast stays active.
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: outro_area,
                at: 10_020_000,
            },
        );
        assert_eq!(
            shared.gpu_pending.load(Ordering::Relaxed),
            0,
            "Pausing replay must clear gpu_pending so the replay worker does not stall audio"
        );
        // Age the 300ms surface-change debounce deterministically without sleeping.
        if let Some((_, since)) = readback.surface.candidate.as_mut() {
            *since -= 400_000;
        }
        gl.next_pixel_byte.set(0x22);
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: outro_area,
                at: 10_400_000,
            },
        );
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: outro_area,
                at: 10_405_000,
            },
        );

        let outro_bc = bc_rx
            .try_recv()
            .expect("Broadcast must continue receiving outro frames while replay is paused");
        assert_eq!((outro_bc.width, outro_bc.height), (4, 2));
        assert_eq!(outro_bc.rgba[0], 0x22);
        drop(outro_bc);
        assert_eq!(
            shared.generation.load(Ordering::Acquire),
            1,
            "Outro dimension change must NOT bump replay generation or reset replay encoder"
        );
        assert!(
            queue.receive(Duration::ZERO).is_none(),
            "Outro frames must not be submitted to replay"
        );

        // 3. Outro finishes and live gameplay returns at the original 4x4 dimensions.
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area: live_area,
                at: 20_000_000,
            },
        );
        if let Some((_, since)) = readback.surface.candidate.as_mut() {
            *since -= 400_000;
        }
        gl.next_pixel_byte.set(0x33);
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area: live_area,
                at: 20_400_000,
            },
        );
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area: live_area,
                at: 20_405_000,
            },
        );

        assert_eq!(
            shared.generation.load(Ordering::Acquire),
            1,
            "Returning to original live dimensions after roll must NOT reset replay"
        );
        let resumed_replay = queue
            .receive(Duration::ZERO)
            .expect("Replay must seamlessly resume receiving 4x4 gameplay frames");
        assert_eq!((resumed_replay.width, resumed_replay.height), (4, 4));
        assert_eq!(resumed_replay.rgba[0], 0x33);
        queue.recycle(resumed_replay.generation, resumed_replay.rgba);
        while bc_rx.try_recv().is_ok() {}

        // 4. Same-dimension roll pause: an in-flight broadcast-only slot (`generation: None`)
        //    must be discarded and never leaked into Replay when Replay resumes.
        gl.next_pixel_byte.set(0x44);
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: live_area,
                at: 30_000_000,
            },
        );
        assert_eq!(readback.pending.len(), 1);
        assert!(readback.pending.front().unwrap().generation.is_none());
        gl.next_pixel_byte.set(0x55);
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area: live_area,
                at: 30_020_000,
            },
        );
        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area: live_area,
                at: 30_025_000,
            },
        );
        let after_same_size = queue
            .receive(Duration::ZERO)
            .expect("Replay should receive post-roll gameplay frame");
        assert_eq!(
            after_same_size.rgba[0], 0x55,
            "Broadcast-only roll slot (0x44) must never leak into replay"
        );
        queue.recycle(after_same_size.generation, after_same_size.rgba);

        // 5. If gameplay itself changed to match the outro's 4x2 size while Replay was paused,
        //    resuming Replay must detect `replay_surface != (4, 2)` and bump generation safely.
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: outro_area,
                at: 40_000_000,
            },
        );
        if let Some((_, since)) = readback.surface.candidate.as_mut() {
            *since -= 400_000;
        }
        readback.capture_with(
            &gl,
            None,
            Some(&bc),
            CaptureRequest {
                area: outro_area,
                at: 40_400_000,
            },
        );
        assert_eq!(shared.generation.load(Ordering::Acquire), 1);

        readback.capture_with(
            &gl,
            Some(&runtime),
            Some(&bc),
            CaptureRequest {
                area: outro_area,
                at: 40_500_000,
            },
        );
        assert_eq!(
            shared.generation.load(Ordering::Acquire),
            2,
            "Resuming replay at a different surface size than before the roll must bump generation"
        );
        assert_eq!(readback.replay_surface, Some((4, 2)));
    }
}
