use super::networking::send_ws_command;
use crate::app::AppState;
use crate::devices::filter_type::CrtFilter;
use crate::video;
use eframe::egui;
use eframe::egui_glow;
use std::sync::atomic::Ordering;

fn capture_frame_pixels_raw(
    gl: &eframe::glow::Context,
    area: crate::video::gpu::geometry::RenderedArea,
) -> Option<(Vec<u8>, u32, u32)> {
    crate::video::gpu::renderer::read_framebuffer_pixels_raw(gl, area)
}

fn capture_frame_pixels(
    gl: &eframe::glow::Context,
    area: crate::video::gpu::geometry::RenderedArea,
) -> Option<(Vec<u8>, u32, u32)> {
    let (mut raw_pixels, w, h) = capture_frame_pixels_raw(gl, area)?;
    let row_bytes = (w * 4) as usize;
    let mut temp_row = vec![0u8; row_bytes];
    let half_h = (h / 2) as usize;
    for y in 0..half_h {
        let opp_y = (h as usize) - 1 - y;
        let r1_start = y * row_bytes;
        let r2_start = opp_y * row_bytes;
        temp_row.copy_from_slice(&raw_pixels[r1_start..r1_start + row_bytes]);
        raw_pixels.copy_within(r2_start..r2_start + row_bytes, r1_start);
        raw_pixels[r2_start..r2_start + row_bytes].copy_from_slice(&temp_row);
    }
    Some((raw_pixels, w, h))
}

/// Resolves the effective CRT filter to render for the current frame.
///
/// [`CrtFilter::Beam`] remains [`CrtFilter::Beam`] during screenshot capture; the render callback
/// switches [`video::gpu::BeamShaderParams`] into one-shot 1x global persistence mode
/// (`as_steady_state_capture`) so the captured still image preserves Beam's exact brightness,
/// gamma, scanlines, phosphor mask, curvature, and halation without a rolling-shutter slice.
#[inline]
pub fn resolve_paint_crt_filter(filter: CrtFilter, _is_screenshot_capture: bool) -> CrtFilter {
    filter
}

#[inline]
pub fn crt_geometry_for_filter(
    filter: CrtFilter,
    params: &video::gpu::ShaderParams,
    halo_params: &video::gpu::HaloShaderParams,
    beam_params: &video::gpu::BeamShaderParams,
) -> ([f32; 2], f32, i32) {
    match filter {
        CrtFilter::Lottes => ([params.warp_x, params.warp_y], 0.0, 1),
        CrtFilter::Halo => (
            if halo_params.curvature {
                [0.031, 0.041]
            } else {
                [0.0, 0.0]
            },
            halo_params.corner_size,
            2,
        ),
        CrtFilter::Beam => (
            if beam_params.curvature {
                [beam_params.warp_x, beam_params.warp_y]
            } else {
                [0.0, 0.0]
            },
            beam_params.corner_size,
            3,
        ),
        CrtFilter::Off => ([0.0, 0.0], 0.0, 0),
    }
}

#[derive(Clone, Copy)]
struct PlayerModeFlags {
    deck_mode: bool,
    deck_background: bool,
    is_gamescope: bool,
    is_pc98: bool,
    is_pc88: bool,
}

impl PlayerModeFlags {
    fn from_state(state: &AppState) -> Self {
        Self {
            deck_mode: state.steam_deck.is_some(),
            deck_background: state
                .steam_deck
                .as_ref()
                .is_some_and(|deck| deck.tab != crate::steam_deck::Tab::Game),
            is_gamescope: state.gamescope_hook.as_ref().is_some_and(|h| h.is_active),
            is_pc98: state.pc98.is_active,
            is_pc88: state.pc88.is_active,
        }
    }
}

struct RollSnapshot {
    is_preroll_active: bool,
    is_outro_active: bool,
    is_roll_active: bool,
    is_showing_preroll: bool,
    is_showing_outro: bool,
    is_showing_roll: bool,
    fade_alpha: f32,
    preroll_remaining_secs: Option<f64>,
    outro_remaining_secs: Option<f64>,
}

impl RollSnapshot {
    fn from_twitch(tw: &crate::twitch::TwitchState) -> Self {
        let is_preroll_active = tw.preroll.is_some();
        let is_outro_active = tw.outro.is_some();
        let is_showing_preroll = is_preroll_active && !tw.is_preroll_in_fade_in();
        let is_showing_outro = is_outro_active && !tw.is_outro_in_fade_out();
        Self {
            is_preroll_active,
            is_outro_active,
            is_roll_active: is_preroll_active || is_outro_active,
            is_showing_preroll,
            is_showing_outro,
            is_showing_roll: is_showing_preroll || is_showing_outro,
            fade_alpha: tw.roll_fade_alpha(),
            preroll_remaining_secs: tw.preroll_remaining_secs(),
            outro_remaining_secs: tw.outro_remaining_secs(),
        }
    }
}

#[derive(Clone, Copy)]
struct VideoSurfaceGeometry {
    response_rect: egui::Rect,
    texture_size: egui::Vec2,
    ppp: f32,
    output_size: (f32, f32),
    rendered_area_geom: crate::video::gpu::geometry::RenderedArea,
    video_rect: egui::Rect,
}

#[derive(Clone, Copy)]
struct CrtLightingState {
    retro_pc_frame: bool,
    effective_dark_mode: bool,
    retro_pc_ambient_glow: f32,
    night_mode_glow_intensity: f32,
    light_switch_flicker_active: bool,
}

impl CrtLightingState {
    fn compute(state: &mut AppState, filter: CrtFilter, is_showing_roll: bool) -> Self {
        let is_crt_on = !is_showing_roll && filter != CrtFilter::Off;
        let light_switch_flicker_active = state.video.advance_light_switch_flicker();
        let night_mode_active = is_crt_on && state.video.effective_lights_off_night_mode();
        let retro_pc_frame = is_crt_on && state.video.retro_pc_frame;
        let effective_dark_mode =
            is_crt_on && (state.video.retro_pc_frame_dark_mode || night_mode_active);
        let retro_pc_ambient_glow = if night_mode_active {
            (state.video.retro_pc_ambient_glow * 1.50).min(1.0)
        } else if is_showing_roll {
            0.0
        } else {
            state.video.retro_pc_ambient_glow
        };
        let night_mode_glow_intensity = if night_mode_active {
            state.video.night_mode_glow_intensity
        } else {
            0.0
        };
        Self {
            retro_pc_frame,
            effective_dark_mode,
            retro_pc_ambient_glow,
            night_mode_glow_intensity,
            light_switch_flicker_active,
        }
    }

    fn full_window_effects(&self) -> bool {
        self.retro_pc_frame || self.night_mode_glow_intensity > 0.001
    }
}

#[derive(Clone, Copy)]
struct SurfaceCursorState {
    pointer_pos: Option<egui::Pos2>,
    software_mouse_active: bool,
    real_mouse_active: bool,
    passthrough_hide_host_cursor: bool,
    software_mouse_pos: Option<(f32, f32)>,
    software_mouse_clip: Option<[i32; 4]>,
}

impl SurfaceCursorState {
    fn should_hide_host_cursor(&self) -> bool {
        self.software_mouse_active || self.real_mouse_active || self.passthrough_hide_host_cursor
    }
}

#[derive(Clone, Copy)]
struct FrameGenSnapshot {
    active: bool,
    show_interpolated: bool,
    params: crate::video::gpu::FfxFrameGenParams,
    effective_captured_at: Option<i64>,
}

struct PlayerFrameContext {
    modes: PlayerModeFlags,
    passthrough_active: bool,
    is_window_focused: bool,
    filter: CrtFilter,
    roll: RollSnapshot,
    geom: VideoSurfaceGeometry,
    lighting: CrtLightingState,
    cursor: SurfaceCursorState,
    framegen: FrameGenSnapshot,
    active_frame: Option<std::sync::Arc<crate::video::types::RawFrame>>,
    mining_capture_this_frame: bool,
    screenshot_capture_this_frame: bool,
    bank_capture: crate::bank::BankCaptureHandle,
    screenshot_capture: crate::screenshot::ScreenshotCaptureHandle,
    ocr_dispatch: crate::ocr::models::OcrDispatchHandle,
    time: f32,
}

struct PaintSourceInput {
    rect: egui::Rect,
    ppp: f32,
    texture_size: egui::Vec2,
    latest_frame: Option<std::sync::Arc<crate::video::types::RawFrame>>,
    video_texture_id: Option<egui::TextureId>,
    latest_dmabuf_frame: Option<std::sync::Arc<crate::gamescope::pipewire_dma::DmaBufFrame>>,
    egl_importer:
        Option<std::sync::Arc<std::sync::Mutex<crate::gamescope::egl::EglDmaBufImporter>>>,
    stream_res: (u32, u32),
}

struct PaintCaptureHandles {
    replay_gpu: std::sync::Arc<std::sync::Mutex<crate::replay::gpu::Readback>>,
    replay: Option<crate::replay::gpu::RuntimeView>,
    ocr_dispatch: crate::ocr::models::OcrDispatchHandle,
    bank_capture: crate::bank::BankCaptureHandle,
    screenshot_capture: crate::screenshot::ScreenshotCaptureHandle,
}

#[derive(Clone, Copy)]
struct PaintOverlayFlags {
    capture_overlays: bool,
    webcam_enabled: bool,
    whiteboard_visible: bool,
    is_roll_active: bool,
    mining_capture_this_frame: bool,
    retro_pc_frame: bool,
    retro_pc_ambient_glow: f32,
}

struct SharedPaintContext {
    renderer: std::sync::Arc<std::sync::Mutex<crate::video::gpu::CrtFilterRenderer>>,
    source: PaintSourceInput,
    fft_filter: Option<std::sync::Arc<std::sync::Mutex<crate::video::gpu::FftFilter>>>,
    fft_threshold: f32,
    fft_black: f32,
    captures: PaintCaptureHandles,
    flags: PaintOverlayFlags,
    software_mouse_pos: Option<(f32, f32)>,
    software_mouse_clip: Option<[i32; 4]>,
    framegen: FrameGenSnapshot,
    time: f32,
}

impl SharedPaintContext {
    fn output_size(&self) -> (f32, f32) {
        (
            self.source.rect.width() * self.source.ppp,
            self.source.rect.height() * self.source.ppp,
        )
    }

    fn import_fallback_texture(
        &self,
        painter: &egui_glow::Painter,
    ) -> Option<eframe::glow::Texture> {
        unsafe {
            crate::gamescope::egl::drain_orphaned_dma_textures(painter.gl());
        }
        let mut fallback_tex = self
            .source
            .video_texture_id
            .and_then(|id| painter.texture(id));
        let (Some(importer_arc), Some(dma_frame)) =
            (&self.source.egl_importer, &self.source.latest_dmabuf_frame)
        else {
            return fallback_tex;
        };
        if let Ok(mut importer) = importer_arc.lock() {
            unsafe {
                if let Some(imported_tex) = importer.import_or_update(painter.gl(), dma_frame) {
                    fallback_tex = Some(imported_tex);
                }
            }
        }
        fallback_tex
    }

    fn resolve_resolution(&self) -> (u32, u32) {
        if let Some(f) = &self.source.latest_frame {
            return (f.width, f.height);
        }
        if let Some(f) = &self.source.latest_dmabuf_frame {
            return (f.width, f.height);
        }
        if self.source.stream_res.0 > 0 {
            return self.source.stream_res;
        }
        (
            self.source.texture_size.x as u32,
            self.source.texture_size.y as u32,
        )
    }

    fn captured_timestamp_us(&self) -> i64 {
        self.framegen
            .effective_captured_at
            .or_else(|| {
                self.source
                    .latest_dmabuf_frame
                    .as_ref()
                    .map(|f| f.captured_at)
            })
            .unwrap_or(0)
    }

    fn effective_mouse_overlay(
        &self,
        hide_mouse: bool,
    ) -> crate::video::gpu::renderer::SoftwareMouseOverlay {
        if hide_mouse {
            crate::video::gpu::renderer::SoftwareMouseOverlay {
                pos: None,
                clip: None,
            }
        } else {
            crate::video::gpu::renderer::SoftwareMouseOverlay {
                pos: self.software_mouse_pos,
                clip: self.software_mouse_clip,
            }
        }
    }

    fn prepare_ocr_buffer(
        &self,
        renderer: &mut crate::video::gpu::CrtFilterRenderer,
        capture_requested: bool,
    ) {
        renderer.capture_ocr_async_next_paint = capture_requested;
        if renderer.ocr_recycled_buffer.is_none()
            && (renderer.capture_ocr_async_next_paint || renderer.has_pending_ocr_readback())
        {
            renderer.ocr_recycled_buffer = self.captures.ocr_dispatch.try_take_recycled_buffer();
        }
    }

    fn dispatch_ocr_capture(&self, captured: Option<(Vec<u8>, u32, u32)>) {
        if let Some((pixels, width, height)) = captured {
            self.captures
                .ocr_dispatch
                .dispatch(pixels, crate::ocr::models::ImageSize { width, height });
        }
    }

    fn run_post_paint_captures(
        &self,
        gl: &eframe::glow::Context,
        area: crate::video::gpu::geometry::RenderedArea,
    ) {
        if self.flags.whiteboard_visible {
            return;
        }
        if let Some(request) = self.captures.bank_capture.take_pending() {
            let shot = capture_frame_pixels(gl, area);
            self.captures.bank_capture.save(request, shot);
        }
        if !self.flags.capture_overlays && !self.flags.webcam_enabled && !self.flags.is_roll_active
        {
            self.captures.replay_gpu.lock().unwrap().capture(
                gl,
                self.captures.replay.as_ref(),
                None,
                crate::replay::gpu::CaptureRequest {
                    area,
                    at: self.captured_timestamp_us(),
                },
            );
        }
    }
}

struct CrtCaptureFlags {
    is_mining_capture: bool,
    is_phone_photo_capture: bool,
    hide_mouse_capture: bool,
    is_screenshot_capture: bool,
}

#[derive(Clone, Copy)]
struct CrtResolvedGeometry {
    resolution: (u32, u32),
    output_size: (f32, f32),
    warp: [f32; 2],
    corner_size: f32,
    filter_type: i32,
}

struct CrtPaintJob {
    shared: SharedPaintContext,
    filter: CrtFilter,
    params: video::gpu::ShaderParams,
    halo_params: video::gpu::HaloShaderParams,
    beam_params: video::gpu::BeamShaderParams,
    cathode_params: video::gpu::CathodeInterferenceShaderParams,
    audio_reactive_params: video::gpu::AudioReactiveShaderParams,
    glass_params: video::gpu::GlassShaderParams,
    pixelate: bool,
    effective_dark_mode: bool,
    night_mode_glow_intensity: f32,
}

impl CrtPaintJob {
    fn compute_capture_flags(&self) -> CrtCaptureFlags {
        let is_mining_capture = self.shared.captures.bank_capture.has_pending();
        let has_screenshot = self.shared.captures.screenshot_capture.has_pending();
        let is_phone_photo_capture = self.shared.captures.screenshot_capture.pending_mode()
            == Some(crate::screenshot::ScreenshotMode::PhonePhoto);
        let mining_counts = if self.shared.flags.whiteboard_visible {
            self.shared.flags.mining_capture_this_frame && is_mining_capture
        } else {
            is_mining_capture
        };
        CrtCaptureFlags {
            is_mining_capture,
            is_phone_photo_capture,
            hide_mouse_capture: is_mining_capture || has_screenshot,
            is_screenshot_capture: mining_counts || has_screenshot,
        }
    }

    fn resolve_paint_geometry(&self, paint_filter: CrtFilter) -> CrtResolvedGeometry {
        let (warp, corner_size, filter_type) = crt_geometry_for_filter(
            paint_filter,
            &self.params,
            &self.halo_params,
            &self.beam_params,
        );
        CrtResolvedGeometry {
            resolution: self.shared.resolve_resolution(),
            output_size: self.shared.output_size(),
            warp,
            corner_size,
            filter_type,
        }
    }

    fn adjusted_post_params(
        &self,
        paint_filter: CrtFilter,
        geom: CrtResolvedGeometry,
    ) -> (
        video::gpu::AudioReactiveShaderParams,
        video::gpu::GlassShaderParams,
    ) {
        let mut audio_reactive = self.audio_reactive_params.clone();
        let mut glass = self.glass_params.clone();
        if paint_filter != self.filter {
            audio_reactive.warp = geom.warp;
            audio_reactive.corner_size = geom.corner_size;
            audio_reactive.filter_type = geom.filter_type;
            glass.warp = geom.warp;
            glass.corner_size = geom.corner_size;
            glass.filter_type = geom.filter_type;
        }
        (audio_reactive, glass)
    }

    fn fft_filter_request(&self) -> crate::video::gpu::renderer::FftFilterRequest {
        crate::video::gpu::renderer::FftFilterRequest {
            filter: self.shared.fft_filter.clone(),
            mask_threshold: self.shared.fft_threshold,
            black_threshold: self.shared.fft_black,
        }
    }

    fn build_paint_request(
        &self,
        fallback_texture: Option<eframe::glow::Texture>,
        paint_filter: CrtFilter,
        geom: CrtResolvedGeometry,
        flags: &CrtCaptureFlags,
    ) -> crate::video::gpu::renderer::PaintFrameRequest {
        let (audio_reactive_params, glass_params) = self.adjusted_post_params(paint_filter, geom);
        let run_beam = paint_filter == CrtFilter::Beam;
        let effective_beam_params = if flags.is_screenshot_capture && run_beam {
            self.beam_params.as_steady_state_capture()
        } else {
            self.beam_params.clone()
        };
        crate::video::gpu::renderer::PaintFrameRequest {
            widget_rect: self.shared.source.rect,
            fallback_texture,
            resolution: geom.resolution,
            output_size: geom.output_size,
            params: self.params.clone(),
            halo_params: self.halo_params.clone(),
            beam_params: effective_beam_params,
            cathode_params: self.cathode_params.clone(),
            audio_reactive_params: Some(audio_reactive_params),
            glass_params: Some(glass_params),
            time: self.shared.time,
            flags: crate::video::gpu::renderer::PaintPipelineFlags {
                run_pixelate: self.pixelate,
                run_lottes: paint_filter == CrtFilter::Lottes,
                run_halo: paint_filter == CrtFilter::Halo,
                run_beam,
                skip_popup: flags.is_mining_capture,
            },
            fft: self.fft_filter_request(),
            mouse: self
                .shared
                .effective_mouse_overlay(flags.hide_mouse_capture),
        }
    }

    fn draw_retro_frame_if_enabled(
        &self,
        renderer: &mut crate::video::gpu::CrtFilterRenderer,
        gl: &eframe::glow::Context,
        geom: CrtResolvedGeometry,
    ) {
        if !self.shared.flags.retro_pc_frame {
            return;
        }
        renderer.draw_retro_frame(
            gl,
            &crate::video::gpu::renderer::RetroFrameRequest {
                resolution: geom.resolution,
                output_size: geom.output_size,
                horizontal_stretch: self.params.horizontal_stretch,
                border_crop: self.params.border_crop,
                warp: geom.warp,
                corner_size: geom.corner_size,
                filter_type: geom.filter_type,
                time: self.shared.time,
                ambient_glow: self.shared.flags.retro_pc_ambient_glow,
                dark_mode: self.effective_dark_mode,
            },
        );
    }

    fn draw_night_glow_if_enabled(
        &self,
        renderer: &mut crate::video::gpu::CrtFilterRenderer,
        gl: &eframe::glow::Context,
        geom: CrtResolvedGeometry,
    ) {
        if self.night_mode_glow_intensity <= 0.001 {
            return;
        }
        renderer.draw_night_mode_glow(
            gl,
            &crate::video::gpu::renderer::NightGlowRequest {
                resolution: geom.resolution,
                output_size: geom.output_size,
                horizontal_stretch: self.params.horizontal_stretch,
                border_crop: self.params.border_crop,
                warp: geom.warp,
                corner_size: geom.corner_size,
                filter_type: geom.filter_type,
                glow_intensity: self.night_mode_glow_intensity,
            },
        );
    }

    fn prepare_renderer_for_paint(
        &self,
        renderer: &mut crate::video::gpu::CrtFilterRenderer,
        paint_filter: CrtFilter,
        is_screenshot_capture: bool,
    ) {
        let capture_ocr = paint_filter == self.filter
            && self.shared.captures.ocr_dispatch.take_capture_requested();
        self.shared.prepare_ocr_buffer(renderer, capture_ocr);
        let run_beam = paint_filter == CrtFilter::Beam;
        renderer.framegen_next_paint = Some(crate::video::gpu::FrameGenPaintRequest {
            enabled: self.shared.framegen.active && !run_beam,
            show_interpolated: self.shared.framegen.show_interpolated
                && !run_beam
                && !is_screenshot_capture,
            params: self.shared.framegen.params,
        });
    }

    fn execute(&self, painter: &egui_glow::Painter) {
        let mut renderer = self.shared.renderer.lock().unwrap();
        let fallback_tex = self.shared.import_fallback_texture(painter);
        let flags = self.compute_capture_flags();
        let paint_filter = resolve_paint_crt_filter(self.filter, flags.is_screenshot_capture);
        let geom = self.resolve_paint_geometry(paint_filter);

        self.prepare_renderer_for_paint(&mut renderer, paint_filter, flags.is_screenshot_capture);
        let req = self.build_paint_request(fallback_tex, paint_filter, geom, &flags);
        let rendered_area = renderer.paint(
            painter.gl(),
            painter,
            self.shared.source.latest_frame.as_deref(),
            &req,
        );
        self.shared
            .dispatch_ocr_capture(renderer.last_ocr_capture.take());
        if !flags.is_phone_photo_capture {
            self.draw_retro_frame_if_enabled(&mut renderer, painter.gl(), geom);
            self.draw_night_glow_if_enabled(&mut renderer, painter.gl(), geom);
        }

        let full_window =
            self.shared.flags.retro_pc_frame || self.night_mode_glow_intensity > 0.001;
        let capture_area = if full_window {
            crate::video::gpu::geometry::RenderedArea::full(geom.output_size)
        } else {
            rendered_area
        };
        self.shared
            .run_post_paint_captures(painter.gl(), capture_area);
    }
}

struct PassthroughCaptureFlags {
    is_mining_capture: bool,
    is_phone_photo_capture: bool,
    force_real: bool,
}

struct PassthroughPaintJob {
    shared: SharedPaintContext,
    is_showing_roll: bool,
    background_color: [f32; 3],
    horizontal_stretch: f32,
    vibrance: f32,
    scaler_filter: u8,
    fsr1_sharpness: f32,
    border_crop: [f32; 4],
    scan_color: crate::video::gpu::renderer::ScanColorAdjustments,
    deinterlace: crate::video::gpu::renderer::DeinterlaceSettings,
    median: crate::video::gpu::renderer::MedianSettings,
    render_fft_spectrum: bool,
    glass_params: Option<video::gpu::GlassShaderParams>,
}

impl PassthroughPaintJob {
    fn compute_capture_flags(&self) -> PassthroughCaptureFlags {
        let is_mining_capture = self.shared.captures.bank_capture.has_pending();
        let has_screenshot = self.shared.captures.screenshot_capture.has_pending();
        let is_phone_photo_capture = self.shared.captures.screenshot_capture.pending_mode()
            == Some(crate::screenshot::ScreenshotMode::PhonePhoto);
        PassthroughCaptureFlags {
            is_mining_capture,
            is_phone_photo_capture,
            force_real: is_mining_capture || has_screenshot,
        }
    }

    fn build_request(
        &self,
        fallback_texture: Option<eframe::glow::Texture>,
        resolution: (u32, u32),
        flags: &PassthroughCaptureFlags,
    ) -> crate::video::gpu::renderer::PassthroughDrawRequest {
        crate::video::gpu::renderer::PassthroughDrawRequest {
            widget_rect: self.shared.source.rect,
            fallback_texture,
            resolution,
            output_size: self.shared.output_size(),
            background_color: self.background_color,
            horizontal_stretch: self.horizontal_stretch,
            vibrance: self.vibrance,
            scaler_filter: self.scaler_filter,
            fsr1_sharpness: self.fsr1_sharpness,
            border_crop: self.border_crop,
            scan_color: self.scan_color,
            deinterlace: self.deinterlace,
            median: self.median,
            fft: crate::video::gpu::renderer::FftFilterRequest {
                filter: self.shared.fft_filter.clone(),
                mask_threshold: self.shared.fft_threshold,
                black_threshold: self.shared.fft_black,
            },
            post_effects: crate::video::gpu::renderer::PostEffectsInput {
                cathode: None,
                audio_reactive: None,
                glass: self.glass_params.clone(),
            },
            time: 0.0,
            mouse: self.shared.effective_mouse_overlay(flags.force_real),
            skip_popup: flags.is_mining_capture,
        }
    }

    fn run_passthrough_draw(
        &self,
        painter: &egui_glow::Painter,
        req: &crate::video::gpu::renderer::PassthroughDrawRequest,
        force_real: bool,
    ) -> (
        crate::video::gpu::geometry::RenderedArea,
        Option<(Vec<u8>, u32, u32)>,
    ) {
        let mut renderer = self.shared.renderer.lock().unwrap();
        renderer.fallback_captured_at_next_paint = self
            .shared
            .source
            .latest_dmabuf_frame
            .as_ref()
            .map(|f| f.captured_at);
        renderer.render_fft_spectrum_next_paint = self.render_fft_spectrum;
        let capture_ocr = self.shared.captures.ocr_dispatch.take_capture_requested();
        self.shared.prepare_ocr_buffer(&mut renderer, capture_ocr);
        renderer.framegen_next_paint = Some(crate::video::gpu::FrameGenPaintRequest {
            enabled: self.shared.framegen.active,
            show_interpolated: self.shared.framegen.show_interpolated && !force_real,
            params: self.shared.framegen.params,
        });
        let area = renderer.draw_passthrough(
            painter.gl(),
            painter,
            self.shared.source.latest_frame.as_deref(),
            req,
        );
        (area, renderer.last_ocr_capture.take())
    }

    fn draw_retro_frame_if_enabled(
        &self,
        gl: &eframe::glow::Context,
        resolution: (u32, u32),
        output_size: (f32, f32),
    ) {
        self.shared.renderer.lock().unwrap().draw_retro_frame(
            gl,
            &crate::video::gpu::renderer::RetroFrameRequest {
                resolution,
                output_size,
                horizontal_stretch: self.horizontal_stretch,
                border_crop: self.border_crop,
                warp: [0.0, 0.0],
                corner_size: 0.0,
                filter_type: 0,
                time: self.shared.time,
                ambient_glow: self.shared.flags.retro_pc_ambient_glow,
                dark_mode: false,
            },
        );
    }

    fn execute(&self, painter: &egui_glow::Painter) {
        let fallback_tex = self.shared.import_fallback_texture(painter);
        let res = self.shared.resolve_resolution();
        let flags = self.compute_capture_flags();
        let req = self.build_request(fallback_tex, res, &flags);
        let (rendered_area, ocr_captured) =
            self.run_passthrough_draw(painter, &req, flags.force_real);
        self.shared.dispatch_ocr_capture(ocr_captured);

        let output_size = self.shared.output_size();
        if self.shared.flags.retro_pc_frame
            && !self.is_showing_roll
            && !flags.is_phone_photo_capture
        {
            self.draw_retro_frame_if_enabled(painter.gl(), res, output_size);
        }

        let capture_area = if self.shared.flags.retro_pc_frame {
            crate::video::gpu::geometry::RenderedArea::full(output_size)
        } else {
            rendered_area
        };
        self.shared
            .run_post_paint_captures(painter.gl(), capture_area);
    }
}

fn reset_passthrough_focus(state: &mut AppState, ctx: &egui::Context) {
    state.ui.reset_cursor_state_cache();
    ctx.memory_mut(|m| {
        m.stop_text_input();
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
    ctx.request_repaint();
}

fn handle_gamescope_hotkeys(state: &mut AppState, ctx: &egui::Context) {
    if !ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)) {
        return;
    }
    if let Some(hook) = &mut state.gamescope_hook {
        let _now_enabled = hook.toggle_passthrough();
        reset_passthrough_focus(state, ctx);
    }
}

fn handle_pc98_hotkeys(state: &mut AppState, ctx: &egui::Context) {
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)) {
        let _now_enabled = state.pc98.toggle_passthrough();
        reset_passthrough_focus(state, ctx);
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F5)) {
        let slot = state.pc98.active_slot;
        state
            .pc98
            .send_command(crate::pc98::Pc98Command::SaveState { slot });
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F9)) {
        let slot = state.pc98.active_slot;
        state
            .pc98
            .send_command(crate::pc98::Pc98Command::LoadState { slot });
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F6)) {
        let slot = state.pc98.cycle_slot(-1);
        state.info(format!(
            "Selected PC-98 Save Slot {slot} (Shift+F5 Save / Shift+F9 Load)"
        ));
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F7)) {
        let slot = state.pc98.cycle_slot(1);
        state.info(format!(
            "Selected PC-98 Save Slot {slot} (Shift+F5 Save / Shift+F9 Load)"
        ));
    }
}

fn handle_pc88_hotkeys(state: &mut AppState, ctx: &egui::Context) {
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)) {
        let _now_enabled = state.pc88.toggle_passthrough();
        reset_passthrough_focus(state, ctx);
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F5)) {
        let slot = state.pc88.active_slot;
        state
            .pc88
            .send_command(crate::pc88::Pc88Command::SaveState { slot });
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F9)) {
        let slot = state.pc88.active_slot;
        state
            .pc88
            .send_command(crate::pc88::Pc88Command::LoadState { slot });
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F6)) {
        let slot = state.pc88.cycle_slot(-1);
        state.info(format!(
            "Selected PC-88 Save Slot {slot} (Shift+F5 Save / Shift+F9 Load)"
        ));
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F7)) {
        let slot = state.pc88.cycle_slot(1);
        state.info(format!(
            "Selected PC-88 Save Slot {slot} (Shift+F5 Save / Shift+F9 Load)"
        ));
    }
}

fn handle_passthrough_and_emulator_hotkeys(
    state: &mut AppState,
    ctx: &egui::Context,
    modes: &PlayerModeFlags,
) {
    if modes.deck_mode {
        return;
    }
    if modes.is_gamescope {
        handle_gamescope_hotkeys(state, ctx);
    } else if modes.is_pc98 {
        handle_pc98_hotkeys(state, ctx);
    } else if modes.is_pc88 {
        handle_pc88_hotkeys(state, ctx);
    }
}

fn clear_ocr_and_popup_for_passthrough(state: &mut AppState) {
    state.ocr.is_box_hovered = false;
    state.dict.popup = None;
    if let Some(deck) = &mut state.steam_deck {
        deck.pinned_dictionary = false;
    }
    if let Some(ref r) = state.crt_renderer {
        r.lock().unwrap().popup_primitives.clear();
    }
}

fn sync_window_focus(state: &mut AppState, ctx: &egui::Context) -> bool {
    let is_window_focused = crate::app::is_root_viewport_focused(ctx);
    if state.ui.is_window_focused != is_window_focused {
        state.ui.is_window_focused = is_window_focused;
        state.ui.reset_cursor_state_cache();
    }
    is_window_focused
}

fn drain_gamescope_dma_frames(
    hook: &mut crate::gamescope::GamescopeHookState,
    frames_counter: &mut u32,
) -> bool {
    let Some(dma) = &hook.dma_handle else {
        return false;
    };
    let mut received = false;
    while let Ok(frame) = dma.rx.try_recv() {
        hook.current_dmabuf_frame = Some(std::sync::Arc::new(frame));
        *frames_counter += 1;
        received = true;
    }
    received
}

#[derive(Clone, Copy)]
struct DmaPollOptions {
    deck_mode: bool,
    beam_lockstep_active: bool,
}

fn poll_gamescope_dma_nonblocking(state: &mut AppState, opts: DmaPollOptions) -> bool {
    let Some(hook) = &mut state.gamescope_hook else {
        return false;
    };
    if !hook.is_active {
        return false;
    }
    if !opts.deck_mode {
        hook.poll_late_connections();
    }
    if opts.beam_lockstep_active {
        return false;
    }
    drain_gamescope_dma_frames(hook, &mut state.video_frames_since_last_check)
}

fn handle_manual_ocr_shortcut(state: &mut AppState, ctx: &egui::Context, blocked: bool) {
    // Space to capture OCR; Shift+Space to clear OCR boxes
    if blocked
        || state.ocr.is_constant_scanning_active()
        || ctx.wants_keyboard_input()
        || !ctx.input(|i| i.key_pressed(egui::Key::Space))
    {
        return;
    }
    if ctx.input(|i| i.modifiers.shift) {
        if !state.ocr.boxes.is_empty() {
            state.clear_ocr();
        }
        return;
    }
    if !state.ocr.is_processing.load(Ordering::Relaxed) {
        state
            .ocr
            .backend_shared
            .store(state.ocr.backend.as_u8(), Ordering::Release);
        state.ocr.capture_requested.store(true, Ordering::Release);
        state.info(format!(
            "Capturing screen for {} OCR...",
            state.ocr.backend.short_name()
        ));
        ctx.request_repaint();
    }
    send_ws_command(serde_json::json!({"command": "manual_ocr"}));
}

fn destroy_replay_gpu_when_closed(state: &AppState, ui: &egui::Ui) {
    let gpu = state.replay.gpu.clone();
    ui.painter().add(egui::PaintCallback {
        rect: ui.available_rect_before_wrap(),
        callback: std::sync::Arc::new(egui_glow::CallbackFn::new(move |_, painter| {
            gpu.lock().unwrap().destroy(painter.gl());
        })),
    });
}

fn build_ocr_projection(
    state: &AppState,
    filter: CrtFilter,
    is_showing_roll: bool,
) -> video::gpu::geometry::OcrProjection {
    if is_showing_roll {
        return video::gpu::geometry::OcrProjection::default();
    }
    match filter {
        CrtFilter::Lottes => {
            video::gpu::geometry::OcrProjection::lottes(state.crt.warp_x, state.crt.warp_y)
        }
        CrtFilter::Halo => {
            video::gpu::geometry::OcrProjection::halo(state.halo.curvature, state.halo.halo_zoom)
        }
        CrtFilter::Beam => {
            video::gpu::geometry::OcrProjection::beam(video::gpu::geometry::BeamProjectionConfig {
                curvature: state.beam.curvature,
                warp: [state.beam.warp_x, state.beam.warp_y],
                zoom_percent: state.beam.screen_scale,
            })
        }
        CrtFilter::Off => video::gpu::geometry::OcrProjection::default(),
    }
}

fn select_active_frame(
    state: &AppState,
    roll: &RollSnapshot,
) -> Option<std::sync::Arc<crate::video::types::RawFrame>> {
    if roll.is_showing_preroll {
        state.twitch.preroll_frame()
    } else if roll.is_showing_outro {
        state.twitch.outro_frame()
    } else {
        state.latest_frame.clone()
    }
}

fn clear_crt_overlays_for_roll(state: &AppState) {
    if let Some(ref r) = state.crt_renderer {
        let mut renderer = r.lock().unwrap();
        renderer.popup_primitives.clear();
        renderer.comment_primitives.clear();
        renderer.alert_primitives.clear();
    }
}

fn active_stream_resolution(state: &AppState) -> (u32, u32) {
    if let Some(hook) = &state.gamescope_hook {
        if hook.is_active {
            return hook.resolution();
        }
    }
    state.hardware.selected_resolution
}

fn resolve_source_resolution(
    state: &AppState,
    active_frame: Option<&crate::video::types::RawFrame>,
    texture_size: egui::Vec2,
) -> (u32, u32) {
    if let Some(f) = active_frame {
        return (f.width, f.height);
    }
    if let Some(dim) = state
        .gamescope_hook
        .as_ref()
        .and_then(|h| h.current_dmabuf_frame.as_ref().map(|f| (f.width, f.height)))
    {
        return dim;
    }
    let stream_res = active_stream_resolution(state);
    if stream_res.0 > 0 {
        return stream_res;
    }
    (texture_size.x as u32, texture_size.y as u32)
}

fn apply_scaler_sizing(
    state: &AppState,
    res: (u32, u32),
    output_size: (f32, f32),
    is_showing_roll: bool,
) -> (u32, u32) {
    if is_showing_roll {
        return res;
    }
    let scaler =
        crate::video::types::ScalerFilter::from_u8(state.scaler_filter.load(Ordering::Relaxed));
    let out_u32 = (output_size.0 as u32, output_size.1 as u32);
    let mut fitted = match scaler {
        crate::video::types::ScalerFilter::Anime4kSmall
        | crate::video::types::ScalerFilter::Anime4kMedium
        | crate::video::types::ScalerFilter::Anime4kLarge => {
            video::gpu::geometry::anime4k_size(res, out_u32)
        }
        crate::video::types::ScalerFilter::Fsr1 => video::gpu::geometry::fsr1_size(res, out_u32),
        _ => res,
    };
    if state.video.pixelate_filter_enabled {
        fitted = video::gpu::geometry::pixelate_size(fitted);
    }
    fitted
}

struct SurfaceLayoutRequest {
    response_rect: egui::Rect,
    texture_size: egui::Vec2,
    ppp: f32,
    is_showing_roll: bool,
}

fn compute_video_surface_geometry(
    state: &AppState,
    active_frame: Option<&crate::video::types::RawFrame>,
    req: SurfaceLayoutRequest,
) -> VideoSurfaceGeometry {
    let output_size = (
        req.response_rect.width() * req.ppp,
        req.response_rect.height() * req.ppp,
    );
    let res = resolve_source_resolution(state, active_frame, req.texture_size);
    let fitted_res = apply_scaler_sizing(state, res, output_size, req.is_showing_roll);
    let h_stretch = if req.is_showing_roll {
        1.0
    } else {
        state.video.horizontal_stretch
    };
    let rendered_area_geom =
        crate::video::gpu::geometry::RenderedArea::fit(fitted_res, output_size, h_stretch);
    let video_rect_min = req.response_rect.min
        + egui::vec2(
            rendered_area_geom.x as f32 / req.ppp,
            rendered_area_geom.top(output_size.1 as u32) as f32 / req.ppp,
        );
    let video_rect_size = egui::vec2(
        rendered_area_geom.width as f32 / req.ppp,
        rendered_area_geom.height as f32 / req.ppp,
    );
    VideoSurfaceGeometry {
        response_rect: req.response_rect,
        texture_size: req.texture_size,
        ppp: req.ppp,
        output_size,
        rendered_area_geom,
        video_rect: egui::Rect::from_min_size(video_rect_min, video_rect_size),
    }
}

fn consume_passthrough_key_events(ctx: &egui::Context) {
    ctx.input_mut(|i| {
        i.events
            .retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)));
    });
}

fn release_cursor_grab(state: &mut AppState, ctx: &egui::Context) {
    state.ui.set_cursor_grab(ctx, egui::CursorGrab::None);
    ctx.set_cursor_icon(egui::CursorIcon::Default);
}

fn forward_gamescope_passthrough(
    state: &mut AppState,
    ctx: &egui::Context,
    video_rect: egui::Rect,
    is_window_focused: bool,
) {
    let is_cursor_hidden = state
        .gamescope_hook
        .as_ref()
        .is_some_and(|h| h.is_cursor_hidden());
    if is_window_focused && is_cursor_hidden {
        state.ui.set_cursor_grab(ctx, egui::CursorGrab::Locked);
        ctx.set_cursor_icon(egui::CursorIcon::None);
    } else {
        release_cursor_grab(state, ctx);
    }

    if let Some(ref mut hook) = state.gamescope_hook {
        if !is_window_focused {
            // When window loses focus (e.g. Alt+Tab), release inputs to avoid stuck keys
            hook.release_all_inputs();
        } else {
            let target_res = hook.resolution();
            forward_gamescope_inputs(hook, ctx, video_rect, target_res);
        }
    }
    consume_passthrough_key_events(ctx);
}

fn forward_pc98_passthrough(
    state: &mut AppState,
    ctx: &egui::Context,
    video_rect: egui::Rect,
    is_window_focused: bool,
) {
    if is_window_focused && !has_core_system_dialog(state) {
        state.ui.set_cursor_grab(ctx, egui::CursorGrab::Locked);
        ctx.set_cursor_icon(egui::CursorIcon::None);
        let target_res = state.pc98.resolution;
        crate::pc98::input::forward_pc98_inputs(&mut state.pc98, ctx, video_rect, target_res);
    } else {
        release_cursor_grab(state, ctx);
        state.pc98.release_all_inputs();
    }
    consume_passthrough_key_events(ctx);
}

fn forward_pc88_passthrough(
    state: &mut AppState,
    ctx: &egui::Context,
    video_rect: egui::Rect,
    is_window_focused: bool,
) {
    if is_window_focused && !has_core_system_dialog(state) {
        state.ui.set_cursor_grab(ctx, egui::CursorGrab::Locked);
        ctx.set_cursor_icon(egui::CursorIcon::None);
        let target_res = state.pc88.resolution;
        crate::pc98::input::forward_pc88_inputs(&mut state.pc88, ctx, video_rect, target_res);
    } else {
        release_cursor_grab(state, ctx);
        state.pc88.release_all_inputs();
    }
    consume_passthrough_key_events(ctx);
}

struct InputForwardContext {
    modes: PlayerModeFlags,
    passthrough_active: bool,
    is_window_focused: bool,
    video_rect: egui::Rect,
}

fn handle_surface_input_forwarding(
    state: &mut AppState,
    ctx: &egui::Context,
    info: &InputForwardContext,
) {
    if info.modes.deck_mode {
        crate::steam_deck::forward_inputs(state, ctx, info.video_rect);
    } else if info.modes.is_gamescope && info.passthrough_active {
        forward_gamescope_passthrough(state, ctx, info.video_rect, info.is_window_focused);
    } else if info.modes.is_gamescope {
        release_cursor_grab(state, ctx);
    } else if info.modes.is_pc98 && info.passthrough_active {
        forward_pc98_passthrough(state, ctx, info.video_rect, info.is_window_focused);
    } else if info.modes.is_pc98 {
        release_cursor_grab(state, ctx);
    } else if info.modes.is_pc88 && info.passthrough_active {
        forward_pc88_passthrough(state, ctx, info.video_rect, info.is_window_focused);
    } else if info.modes.is_pc88 {
        release_cursor_grab(state, ctx);
    }
}

fn wait_for_gamescope_dma_frame(state: &mut AppState) {
    // Keep UI surface rendering strictly tied to Gamescope's frame delivery in both active
    // and input-paused modes, preventing 144Hz presentation spikes on hover/mouse movement.
    let Some(ref mut hook) = state.gamescope_hook else {
        return;
    };
    if !hook.is_active {
        return;
    }
    let Some(dma) = &hook.dma_handle else {
        return;
    };
    if let Ok(frame) = dma.rx.recv_timeout(std::time::Duration::from_millis(25)) {
        hook.current_dmabuf_frame = Some(std::sync::Arc::new(frame));
        state.video_frames_since_last_check += 1;
        while let Ok(extra) = dma.rx.try_recv() {
            hook.current_dmabuf_frame = Some(std::sync::Arc::new(extra));
            state.video_frames_since_last_check += 1;
        }
    }
}

fn sample_surface_pointer_pos(ui: &egui::Ui) -> Option<egui::Pos2> {
    ui.input(|i| {
        if let Some(pos) = i.pointer.hover_pos() {
            Some(pos)
        } else if i.pointer.any_down() {
            i.pointer.latest_pos()
        } else {
            None
        }
    })
}

fn compute_software_mouse_overlay(
    pointer_pos: Option<egui::Pos2>,
    crt_surface: egui::Rect,
    geom: &VideoSurfaceGeometry,
) -> (Option<(f32, f32)>, Option<[i32; 4]>) {
    let ppp = geom.ppp;
    let origin = geom.response_rect.min;
    let pos = pointer_pos.map(|p| ((p.x - origin.x) * ppp, (p.y - origin.y) * ppp));
    let clip_min_x = ((crt_surface.min.x - origin.x) * ppp).round() as i32;
    let clip_max_x = ((crt_surface.max.x - origin.x) * ppp).round() as i32;
    let clip_min_y = ((crt_surface.min.y - origin.y) * ppp).round() as i32;
    let clip_max_y = ((crt_surface.max.y - origin.y) * ppp).round() as i32;
    let clip_w = (clip_max_x - clip_min_x).max(1);
    let clip_h = (clip_max_y - clip_min_y).max(1);
    let clip_y = (geom.output_size.1 as i32 - clip_max_y).max(0);
    (pos, Some([clip_min_x, clip_y, clip_w, clip_h]))
}

#[derive(Clone, Copy)]
struct CursorEvalFlags {
    deck_background: bool,
    is_window_focused: bool,
}

fn compute_crt_raster_surface(state: &AppState, video_rect: egui::Rect) -> egui::Rect {
    let border_crop = [
        state.video.border_crop_left,
        state.video.border_crop_right,
        state.video.border_crop_top,
        state.video.border_crop_bottom,
    ];
    crate::dict::popup::calculate_crt_raster_surface(
        video_rect,
        border_crop,
        [state.video.underscan_x, state.video.underscan_y],
        [state.video.overscan_x, state.video.overscan_y],
    )
}

fn is_pointer_on_crt_surface(
    state: &AppState,
    pointer_pos: Option<egui::Pos2>,
    crt_surface: egui::Rect,
    response_rect: egui::Rect,
) -> bool {
    pointer_pos.is_some_and(|pos| {
        crt_surface.contains(pos)
            && !state.twitch.overlay_contains(pos)
            && !state.whiteboard.contains_pointer(Some(pos), response_rect)
    })
}

fn compute_surface_cursor_state(
    state: &AppState,
    ui: &egui::Ui,
    geom: &VideoSurfaceGeometry,
    flags: CursorEvalFlags,
) -> SurfaceCursorState {
    let crt_surface = compute_crt_raster_surface(state, geom.video_rect);
    let pointer_pos = sample_surface_pointer_pos(ui);
    let on_crt = is_pointer_on_crt_surface(state, pointer_pos, crt_surface, geom.response_rect);
    let hovering_controls = is_hovering_video_controls(state, pointer_pos, geom.response_rect);
    let software_mouse_active =
        !flags.deck_background && is_software_mouse_active(state, on_crt) && !hovering_controls;
    let real_mouse_active = !flags.deck_background
        && !software_mouse_active
        && flags.is_window_focused
        && is_real_game_cursor_active(state, pointer_pos, geom.video_rect, hovering_controls);
    let passthrough_hide_host_cursor = !flags.deck_background
        && is_passthrough_host_cursor_hidden(
            state,
            pointer_pos,
            geom.video_rect,
            hovering_controls,
        );
    let (software_mouse_pos, software_mouse_clip) = if software_mouse_active {
        compute_software_mouse_overlay(pointer_pos, crt_surface, geom)
    } else {
        (None, None)
    };
    SurfaceCursorState {
        pointer_pos,
        software_mouse_active,
        real_mouse_active,
        passthrough_hide_host_cursor,
        software_mouse_pos,
        software_mouse_clip,
    }
}

fn build_framegen_snapshot(
    state: &AppState,
    is_showing_roll: bool,
    active_frame: Option<&crate::video::types::RawFrame>,
) -> FrameGenSnapshot {
    let active = !is_showing_roll && state.is_ps5_framegen_active();
    let effective_captured_at = active_frame.map(|f| {
        if active {
            state
                .ps5_framegen_pacer
                .effective_captured_at(f.captured_at)
        } else {
            f.captured_at
        }
    });
    FrameGenSnapshot {
        active,
        show_interpolated: active && state.ps5_framegen_pacer.show_interpolated(),
        params: state.ps5.config.framegen_params(),
        effective_captured_at,
    }
}

fn schedule_video_repaints(state: &AppState, ctx: &egui::Context, frame: &PlayerFrameContext) {
    let framegen_continuous_repaint = frame.framegen.active
        && state
            .ps5_framegen_pacer
            .should_request_continuous_repaint(std::time::Instant::now());

    if (!frame.roll.is_showing_roll && frame.filter == CrtFilter::Beam && frame.is_window_focused)
        || framegen_continuous_repaint
    {
        ctx.request_repaint();
    } else if (!frame.roll.is_showing_roll && frame.filter == CrtFilter::Beam)
        || state.cathode_interference.enabled
        || state.should_repaint_audio_reactive()
        || frame.lighting.light_switch_flicker_active
        || frame.roll.is_roll_active
    {
        ctx.request_repaint_after(std::time::Duration::from_nanos(1_000_000_000 / 60));
    }
}

fn build_paint_source_input(state: &AppState, frame: &PlayerFrameContext) -> PaintSourceInput {
    let (latest_dmabuf_frame, egl_importer) = if let Some(hook) = &state.gamescope_hook {
        (hook.current_dmabuf_frame.clone(), hook.egl_importer.clone())
    } else {
        (None, None)
    };
    PaintSourceInput {
        rect: frame.geom.response_rect,
        ppp: frame.geom.ppp,
        texture_size: frame.geom.texture_size,
        latest_frame: frame.active_frame.clone(),
        video_texture_id: state.video_texture.as_ref().map(|t| t.id()),
        latest_dmabuf_frame,
        egl_importer,
        stream_res: active_stream_resolution(state),
    }
}

fn build_paint_capture_handles(
    state: &AppState,
    frame: &PlayerFrameContext,
) -> PaintCaptureHandles {
    PaintCaptureHandles {
        replay_gpu: state.replay.gpu.clone(),
        replay: state
            .replay
            .runtime
            .as_ref()
            .map(crate::replay::gpu::RuntimeView::new),
        ocr_dispatch: frame.ocr_dispatch.clone(),
        bank_capture: frame.bank_capture.clone(),
        screenshot_capture: frame.screenshot_capture.clone(),
    }
}

fn build_shared_paint_context(
    state: &AppState,
    frame: &PlayerFrameContext,
    renderer: std::sync::Arc<std::sync::Mutex<crate::video::gpu::CrtFilterRenderer>>,
    clear_fft_for_roll: bool,
) -> SharedPaintContext {
    let fft_active = !clear_fft_for_roll && state.video.fft_filter_enabled;
    SharedPaintContext {
        renderer,
        source: build_paint_source_input(state, frame),
        fft_filter: fft_active.then(|| state.fft_filter.clone()).flatten(),
        fft_threshold: if clear_fft_for_roll {
            0.0
        } else {
            state.fft_mask_threshold
        },
        fft_black: if clear_fft_for_roll {
            0.0
        } else {
            state.fft_black_threshold
        },
        captures: build_paint_capture_handles(state, frame),
        flags: PaintOverlayFlags {
            capture_overlays: state.replay.config.capture_overlays && !frame.modes.deck_background,
            webcam_enabled: state.webcam.config.enabled,
            whiteboard_visible: !frame.modes.deck_background
                && !frame.roll.is_roll_active
                && state.whiteboard.is_visible(),
            is_roll_active: frame.roll.is_roll_active,
            mining_capture_this_frame: frame.mining_capture_this_frame,
            retro_pc_frame: frame.lighting.retro_pc_frame,
            retro_pc_ambient_glow: frame.lighting.retro_pc_ambient_glow,
        },
        software_mouse_pos: frame.cursor.software_mouse_pos,
        software_mouse_clip: frame.cursor.software_mouse_clip,
        framegen: frame.framegen,
        time: frame.time,
    }
}

fn build_crt_shader_bundle(
    state: &AppState,
    frame: &PlayerFrameContext,
    dma_at: Option<i64>,
) -> (
    video::gpu::ShaderParams,
    video::gpu::HaloShaderParams,
    video::gpu::BeamShaderParams,
) {
    let mut params = video::gpu::ShaderParams::from_state(state);
    let mut halo_params = video::gpu::HaloShaderParams::from_state(state);
    let beam_params = video::gpu::BeamShaderParams::from_state(state);
    params.fallback_captured_at = dma_at;
    params.render_fft_spectrum = state.video.fft_mask_window_open;
    halo_params.source_captured_at = frame.framegen.effective_captured_at.or(dma_at);
    (params, halo_params, beam_params)
}

fn build_crt_paint_job(state: &AppState, frame: &PlayerFrameContext) -> Option<CrtPaintJob> {
    let renderer = state.crt_renderer.as_ref()?.clone();
    let shared = build_shared_paint_context(state, frame, renderer, false);
    let dma_at = shared
        .source
        .latest_dmabuf_frame
        .as_ref()
        .map(|f| f.captured_at);
    let (params, halo_params, beam_params) = build_crt_shader_bundle(state, frame, dma_at);
    let (warp, corner_size, filter_type) =
        crt_geometry_for_filter(frame.filter, &params, &halo_params, &beam_params);

    Some(CrtPaintJob {
        shared,
        filter: frame.filter,
        params,
        halo_params,
        beam_params,
        cathode_params: video::gpu::CathodeInterferenceShaderParams::from_state(state),
        audio_reactive_params: video::gpu::AudioReactiveShaderParams::from_state(
            state,
            warp,
            corner_size,
            filter_type,
        ),
        glass_params: video::gpu::GlassShaderParams::from_state(
            state,
            warp,
            corner_size,
            filter_type,
        ),
        pixelate: state.video.pixelate_filter_enabled,
        effective_dark_mode: frame.lighting.effective_dark_mode,
        night_mode_glow_intensity: frame.lighting.night_mode_glow_intensity,
    })
}

fn build_passthrough_scan_color(
    state: &AppState,
    is_showing_roll: bool,
) -> crate::video::gpu::renderer::ScanColorAdjustments {
    if is_showing_roll {
        return crate::video::gpu::renderer::ScanColorAdjustments {
            overscan_x: 0.0,
            overscan_y: 0.0,
            underscan_x: 0.0,
            underscan_y: 0.0,
            brightness: 1.0,
            gamma: 1.0,
        };
    }
    crate::video::gpu::renderer::ScanColorAdjustments {
        overscan_x: state.video.overscan_x,
        overscan_y: state.video.overscan_y,
        underscan_x: state.video.underscan_x,
        underscan_y: state.video.underscan_y,
        brightness: state.video.brightness,
        gamma: state.video.gamma,
    }
}

fn build_passthrough_deinterlace(
    state: &AppState,
    is_showing_roll: bool,
) -> crate::video::gpu::renderer::DeinterlaceSettings {
    if is_showing_roll {
        return crate::video::gpu::renderer::DeinterlaceSettings {
            enabled: false,
            mode: 0,
            blend: 0.0,
            motion_threshold: 0.0,
            line_spacing: 1.0,
            spatial_mix: 0.0,
        };
    }
    crate::video::gpu::renderer::DeinterlaceSettings {
        enabled: state.video.deinterlace_filter_enabled,
        mode: state.video.deinterlace_mode,
        blend: state.video.deinterlace_blend,
        motion_threshold: state.video.deinterlace_motion_threshold,
        line_spacing: state.video.deinterlace_line_spacing,
        spatial_mix: state.video.deinterlace_spatial_mix,
    }
}

fn build_passthrough_border_crop(state: &AppState, is_showing_roll: bool) -> [f32; 4] {
    if is_showing_roll {
        [0.0; 4]
    } else {
        [
            state.video.border_crop_left,
            state.video.border_crop_right,
            state.video.border_crop_top,
            state.video.border_crop_bottom,
        ]
    }
}

fn passthrough_background_color(state: &AppState, is_showing_roll: bool) -> [f32; 3] {
    if !is_showing_roll && state.video.use_magenta_background {
        [1.0, 0.0, 1.0]
    } else {
        [0.0, 0.0, 0.0]
    }
}

fn build_passthrough_median(
    state: &AppState,
    is_showing_roll: bool,
) -> crate::video::gpu::renderer::MedianSettings {
    crate::video::gpu::renderer::MedianSettings {
        enabled: !is_showing_roll && state.video.median_filter_enabled,
        mix: if is_showing_roll {
            0.0
        } else {
            state.video.median_mix
        },
    }
}

fn build_passthrough_paint_job(
    state: &AppState,
    frame: &PlayerFrameContext,
) -> PassthroughPaintJob {
    let renderer = state
        .crt_renderer
        .as_ref()
        .expect("Renderer not initialized")
        .clone();
    let roll = frame.roll.is_showing_roll;
    PassthroughPaintJob {
        shared: build_shared_paint_context(state, frame, renderer, roll),
        is_showing_roll: roll,
        background_color: passthrough_background_color(state, roll),
        horizontal_stretch: if roll {
            1.0
        } else {
            state.video.horizontal_stretch
        },
        vibrance: if roll { 0.0 } else { state.video.vibrance },
        scaler_filter: if roll {
            0
        } else {
            state.scaler_filter.load(Ordering::Relaxed)
        },
        fsr1_sharpness: if roll {
            video::gpu::DEFAULT_FSR1_SHARPNESS
        } else {
            state.video.fsr1_sharpness
        },
        border_crop: build_passthrough_border_crop(state, roll),
        scan_color: build_passthrough_scan_color(state, roll),
        deinterlace: build_passthrough_deinterlace(state, roll),
        median: build_passthrough_median(state, roll),
        render_fft_spectrum: !roll && state.video.fft_mask_window_open,
        glass_params: (!roll)
            .then(|| video::gpu::GlassShaderParams::from_state(state, [0.0, 0.0], 0.0, 0)),
    }
}

fn add_video_surface_paint_callback(state: &AppState, ui: &egui::Ui, frame: &PlayerFrameContext) {
    let use_crt_pipeline = !frame.roll.is_showing_roll
        && (state.video.pixelate_filter_enabled
            || frame.filter != CrtFilter::Off
            || state.cathode_interference.enabled
            || state.audio_reactive.enabled);
    if use_crt_pipeline {
        let Some(job) = build_crt_paint_job(state, frame) else {
            return;
        };
        ui.painter().add(egui::PaintCallback {
            rect: frame.geom.response_rect,
            callback: std::sync::Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
                job.execute(painter);
            })),
        });
        return;
    }

    let job = build_passthrough_paint_job(state, frame);
    ui.painter().add(egui::PaintCallback {
        rect: frame.geom.response_rect,
        callback: std::sync::Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
            job.execute(painter);
        })),
    });
}

fn effective_capture_area(frame: &PlayerFrameContext) -> crate::video::gpu::geometry::RenderedArea {
    if frame.lighting.full_window_effects() {
        crate::video::gpu::geometry::RenderedArea::full(frame.geom.output_size)
    } else {
        frame.geom.rendered_area_geom
    }
}

fn add_whiteboard_mining_capture_callback(ctx: &egui::Context, frame: &PlayerFrameContext) {
    let bank_capture_cb = frame.bank_capture.clone();
    let repaint_ctx = ctx.clone();
    let capture_area = effective_capture_area(frame);
    let wb_capture_cb = egui::PaintCallback {
        rect: frame.geom.response_rect,
        callback: std::sync::Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
            if let Some(request) = bank_capture_cb.take_pending() {
                let shot = capture_frame_pixels(painter.gl(), capture_area);
                bank_capture_cb.save(request, shot);
                repaint_ctx.request_repaint();
            }
        })),
    };
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::PanelResizeLine,
        egui::Id::new("whiteboard_overlay"),
    ))
    .add(wb_capture_cb);
}

fn add_screenshot_capture_callback(
    state: &AppState,
    ctx: &egui::Context,
    frame: &PlayerFrameContext,
) {
    let screenshot_capture_cb = frame.screenshot_capture.clone();
    let clipboard_cb = state.replay.clipboard();
    let repaint_ctx = ctx.clone();
    let normal_capture_area = effective_capture_area(frame);
    let screen_only_area = frame.geom.rendered_area_geom;
    let shot_cb = egui::PaintCallback {
        rect: frame.geom.response_rect,
        callback: std::sync::Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
            if let Some(request) = screenshot_capture_cb.take_pending() {
                let area = match request.mode {
                    crate::screenshot::ScreenshotMode::Normal => normal_capture_area,
                    crate::screenshot::ScreenshotMode::PhonePhoto => screen_only_area,
                };
                let shot = capture_frame_pixels(painter.gl(), area);
                screenshot_capture_cb.save_to_clipboard(
                    request,
                    shot,
                    clipboard_cb.clone(),
                    repaint_ctx.clone(),
                );
                repaint_ctx.request_repaint();
            }
        })),
    };
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::PanelResizeLine,
        egui::Id::new("whiteboard_overlay"),
    ))
    .add(shot_cb);
}

fn draw_whiteboard_and_capture_callbacks(
    state: &mut AppState,
    ctx: &egui::Context,
    frame: &PlayerFrameContext,
) {
    if frame.modes.deck_background || frame.roll.is_roll_active {
        return;
    }
    crate::ui::whiteboard::draw_whiteboard(state, ctx, frame.geom.response_rect);
    if state.whiteboard.is_visible() && frame.mining_capture_this_frame {
        add_whiteboard_mining_capture_callback(ctx, frame);
    } else if state.whiteboard.is_visible() && state.bank.has_pending() {
        ctx.request_repaint();
    }
    if frame.screenshot_capture_this_frame {
        add_screenshot_capture_callback(state, ctx, frame);
    }
}

fn sync_gamescope_cursor_texture(
    hook: &mut crate::gamescope::GamescopeHookState,
    ctx: &egui::Context,
    img: &crate::gamescope::x11_cursor::GameCursorImage,
) {
    let needs_new_texture = match &hook.cursor_texture {
        Some((serial, _)) => *serial != img.cursor_serial,
        None => true,
    };
    if !needs_new_texture {
        return;
    }
    let color_image = egui::ColorImage::from_rgba_premultiplied(
        [img.width as usize, img.height as usize],
        &img.rgba_pixels,
    );
    let texture = ctx.load_texture(
        "gamescope_game_cursor",
        color_image,
        egui::TextureOptions::LINEAR,
    );
    hook.cursor_texture = Some((img.cursor_serial, texture));
}

fn compute_gamescope_cursor_rect(
    video_rect: egui::Rect,
    target_res: (u32, u32),
    pos: egui::Pos2,
    img: &crate::gamescope::x11_cursor::GameCursorImage,
) -> egui::Rect {
    let scale_x = if target_res.0 > 0 {
        video_rect.width() / target_res.0 as f32
    } else {
        1.0
    };
    let scale_y = if target_res.1 > 0 {
        video_rect.height() / target_res.1 as f32
    } else {
        1.0
    };
    let top_left = egui::pos2(
        pos.x - img.xhot as f32 * scale_x,
        pos.y - img.yhot as f32 * scale_y,
    );
    egui::Rect::from_min_size(
        top_left,
        egui::vec2(img.width as f32 * scale_x, img.height as f32 * scale_y),
    )
}

fn draw_real_gamescope_cursor(
    state: &mut AppState,
    ui: &egui::Ui,
    ctx: &egui::Context,
    frame: &PlayerFrameContext,
) {
    if !frame.cursor.real_mouse_active
        || frame.roll.is_roll_active
        || frame.screenshot_capture_this_frame
    {
        return;
    }
    let Some(hook) = &mut state.gamescope_hook else {
        return;
    };
    let Some(img) = hook.cursor_image() else {
        return;
    };
    sync_gamescope_cursor_texture(hook, ctx, &img);

    let (Some(pos), Some((_, texture))) = (frame.cursor.pointer_pos, &hook.cursor_texture) else {
        return;
    };
    let cursor_rect =
        compute_gamescope_cursor_rect(frame.geom.video_rect, hook.resolution(), pos, &img);
    ui.painter().with_clip_rect(frame.geom.response_rect).image(
        texture.id(),
        cursor_rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
    ui.ctx().set_cursor_icon(egui::CursorIcon::None);
}

fn should_capture_overlay_replay(state: &AppState, frame: &PlayerFrameContext) -> bool {
    if frame.roll.is_roll_active {
        return false;
    }
    let whiteboard_visible = !frame.modes.deck_background && state.whiteboard.is_visible();
    (!frame.modes.deck_background && state.replay.config.capture_overlays)
        || state.webcam.config.enabled
        || whiteboard_visible
}

fn build_broadcast_sink(state: &AppState) -> Option<crate::replay::gpu::BroadcastSink> {
    state
        .twitch
        .broadcast
        .as_ref()
        .map(|b| crate::replay::gpu::BroadcastSink {
            tx: b.video_tx.clone(),
            free_rx: b.video_free_rx.clone(),
            free_tx: b.video_free_tx.clone(),
            dropped: b.metrics.video_dropped.clone(),
        })
}

fn build_replay_runtime_view(
    state: &AppState,
    capture_replay_here: bool,
) -> Option<crate::replay::gpu::RuntimeView> {
    if !capture_replay_here {
        return None;
    }
    state
        .replay
        .runtime
        .as_ref()
        .map(crate::replay::gpu::RuntimeView::new)
}

fn add_overlay_replay_and_broadcast_capture(
    state: &AppState,
    ctx: &egui::Context,
    frame: &PlayerFrameContext,
) {
    let is_broadcasting = state.twitch.is_broadcasting() || state.twitch.broadcast.is_some();
    let capture_replay_here = should_capture_overlay_replay(state, frame);
    if !capture_replay_here && !is_broadcasting {
        return;
    }

    let replay_gpu = state.replay.gpu.clone();
    let replay = build_replay_runtime_view(state, capture_replay_here);
    let broadcast_sink = build_broadcast_sink(state);
    let at = frame
        .framegen
        .effective_captured_at
        .unwrap_or_else(crate::replay::now_us);
    let area = effective_capture_area(frame);

    let callback = egui::PaintCallback {
        rect: frame.geom.response_rect,
        callback: std::sync::Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
            replay_gpu.lock().unwrap().capture(
                painter.gl(),
                replay.as_ref(),
                broadcast_sink.as_ref(),
                crate::replay::gpu::CaptureRequest { area, at },
            );
        })),
    };
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::new("replay_capture_overlay"),
    ))
    .add(callback);
}

fn draw_roll_fade_overlay(ui: &egui::Ui, rect: egui::Rect, roll: &RollSnapshot) {
    if roll.is_roll_active && roll.fade_alpha > 0.001 {
        let black_alpha = (roll.fade_alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        ui.painter()
            .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(black_alpha));
    }
}

fn draw_roll_countdown_if_active(ctx: &egui::Context, rect: egui::Rect, roll: &RollSnapshot) {
    // Rendered on Order::Debug (after Order::Tooltip broadcast capture) so it appears
    // only in the local streamer preview and is never broadcast to Twitch.
    if roll.is_preroll_active {
        if let Some(rem_secs) = roll.preroll_remaining_secs {
            draw_roll_counter_preview(ctx, rect, rem_secs, "PRE-ROLL (PREVIEW)");
        }
    } else if roll.is_outro_active {
        if let Some(rem_secs) = roll.outro_remaining_secs {
            draw_roll_counter_preview(ctx, rect, rem_secs, "OUTRO (PREVIEW)");
        }
    }
}

fn draw_post_video_overlays(
    state: &mut AppState,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    frame: &PlayerFrameContext,
) {
    if !frame.modes.deck_background && !frame.roll.is_roll_active && !frame.passthrough_active {
        crate::ocr::overlay::draw_ocr_overlay(ui, state, frame.geom.video_rect);
    } else {
        state.ocr.is_box_hovered = false;
    }
    if !frame.modes.deck_mode && !frame.roll.is_roll_active {
        crate::ui::niconico::update(state, ctx, frame.geom.video_rect);
        crate::ui::alerts::update(state, ctx, frame.geom.video_rect);
    }
    if state.video_player.is_some() {
        draw_video_file_controls(state, ui, ctx, frame.geom.response_rect);
    }
    if frame.cursor.should_hide_host_cursor() && !frame.roll.is_roll_active {
        ui.ctx().set_cursor_icon(egui::CursorIcon::None);
    }

    draw_whiteboard_and_capture_callbacks(state, ctx, frame);
    if !frame.modes.deck_mode && !frame.roll.is_roll_active {
        crate::ui::webcam_overlay::draw_webcam_overlay(state, ui, ctx, frame.geom.response_rect);
    }
    draw_real_gamescope_cursor(state, ui, ctx, frame);
    draw_roll_fade_overlay(ui, frame.geom.response_rect, &frame.roll);
    add_overlay_replay_and_broadcast_capture(state, ctx, frame);
    draw_roll_countdown_if_active(ctx, frame.geom.response_rect, &frame.roll);
    if state.ps5.is_active && !frame.modes.deck_mode {
        crate::ui::ps5::draw_ps5_overlays(state, ctx);
    }
}

fn handle_double_click_fullscreen(
    state: &AppState,
    ctx: &egui::Context,
    response: &egui::Response,
    frame: &PlayerFrameContext,
) {
    if !frame.modes.deck_mode
        && !frame.passthrough_active
        && !state.ps5.is_modal_prompt_open()
        && !state.ps5.cant_display_warning
        && response.double_clicked()
        && !state
            .whiteboard
            .contains_pointer(frame.cursor.pointer_pos, response.rect)
    {
        let is_fullscreen = !ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(is_fullscreen));
    }
}

struct OpenSurfaceSetup {
    modes: PlayerModeFlags,
    passthrough_active: bool,
    is_window_focused: bool,
    new_dma_frame_received: bool,
    beam_lockstep_active: bool,
}

struct PreparedSurfaceStage {
    response: egui::Response,
    filter: CrtFilter,
    roll: RollSnapshot,
    geom: VideoSurfaceGeometry,
    active_frame: Option<std::sync::Arc<crate::video::types::RawFrame>>,
    mining_capture_this_frame: bool,
    screenshot_capture_this_frame: bool,
}

fn allocate_video_surface_response(ui: &mut egui::Ui) -> egui::Response {
    ui.allocate_response(
        ui.available_size(),
        egui::Sense {
            click: true,
            drag: false,
            focusable: false,
        },
    )
}

fn check_pending_capture_repaints(state: &AppState, ctx: &egui::Context) -> (bool, bool) {
    let mining = state.bank.has_pending();
    let screenshot = state.screenshot.has_pending();
    if mining || screenshot {
        ctx.request_repaint();
    }
    (mining, screenshot)
}

fn sync_ocr_and_roll_frame(
    state: &mut AppState,
    filter: CrtFilter,
) -> (
    RollSnapshot,
    Option<std::sync::Arc<crate::video::types::RawFrame>>,
) {
    state
        .ocr
        .backend_shared
        .store(state.ocr.backend.as_u8(), Ordering::Release);
    let roll = RollSnapshot::from_twitch(&state.twitch);
    state.update_ocr_projection(build_ocr_projection(state, filter, roll.is_showing_roll));
    let active_frame = select_active_frame(state, &roll);
    if roll.is_roll_active {
        clear_crt_overlays_for_roll(state);
    }
    (roll, active_frame)
}

fn prepare_surface_stage(
    state: &mut AppState,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
) -> PreparedSurfaceStage {
    let response = allocate_video_surface_response(ui);
    let texture_size = state
        .video_texture
        .as_ref()
        .expect("Video texture not initialized")
        .size_vec2();
    let filter = CrtFilter::from_u8(state.crt_filter.load(Ordering::Relaxed));
    let (mining_capture_this_frame, screenshot_capture_this_frame) =
        check_pending_capture_repaints(state, ctx);
    let (roll, active_frame) = sync_ocr_and_roll_frame(state, filter);
    let geom = compute_video_surface_geometry(
        state,
        active_frame.as_deref(),
        SurfaceLayoutRequest {
            response_rect: response.rect,
            texture_size,
            ppp: ctx.pixels_per_point(),
            is_showing_roll: roll.is_showing_roll,
        },
    );
    PreparedSurfaceStage {
        response,
        filter,
        roll,
        geom,
        active_frame,
        mining_capture_this_frame,
        screenshot_capture_this_frame,
    }
}

fn forward_inputs_and_pace_gamescope(
    state: &mut AppState,
    ctx: &egui::Context,
    setup: &OpenSurfaceSetup,
    video_rect: egui::Rect,
) {
    handle_surface_input_forwarding(
        state,
        ctx,
        &InputForwardContext {
            modes: setup.modes,
            passthrough_active: setup.passthrough_active,
            is_window_focused: setup.is_window_focused,
            video_rect,
        },
    );
    if setup.modes.is_gamescope && !setup.new_dma_frame_received && !setup.beam_lockstep_active {
        wait_for_gamescope_dma_frame(state);
    }
}

fn compute_frame_visuals(
    state: &mut AppState,
    ui: &egui::Ui,
    setup: &OpenSurfaceSetup,
    stage: &PreparedSurfaceStage,
) -> (CrtLightingState, SurfaceCursorState, FrameGenSnapshot) {
    let lighting = CrtLightingState::compute(state, stage.filter, stage.roll.is_showing_roll);
    let cursor = compute_surface_cursor_state(
        state,
        ui,
        &stage.geom,
        CursorEvalFlags {
            deck_background: setup.modes.deck_background,
            is_window_focused: setup.is_window_focused,
        },
    );
    let framegen = build_framegen_snapshot(
        state,
        stage.roll.is_showing_roll,
        stage.active_frame.as_deref(),
    );
    (lighting, cursor, framegen)
}

fn prepare_open_surface_frame(
    state: &mut AppState,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    setup: OpenSurfaceSetup,
) -> (egui::Response, PlayerFrameContext) {
    let stage = prepare_surface_stage(state, ui, ctx);
    forward_inputs_and_pace_gamescope(state, ctx, &setup, stage.geom.video_rect);
    let (lighting, cursor, framegen) = compute_frame_visuals(state, ui, &setup, &stage);
    let frame = PlayerFrameContext {
        modes: setup.modes,
        passthrough_active: setup.passthrough_active,
        is_window_focused: setup.is_window_focused,
        filter: stage.filter,
        roll: stage.roll,
        geom: stage.geom,
        lighting,
        cursor,
        framegen,
        active_frame: stage.active_frame,
        mining_capture_this_frame: stage.mining_capture_this_frame,
        screenshot_capture_this_frame: stage.screenshot_capture_this_frame,
        bank_capture: state.bank.capture_handle(),
        screenshot_capture: state.screenshot.capture_handle(),
        ocr_dispatch: state.ocr.dispatch_handle(),
        time: ui.input(|i| i.time) as f32,
    };
    (stage.response, frame)
}

fn is_beam_lockstep_active(
    state: &AppState,
    modes: &PlayerModeFlags,
    is_window_focused: bool,
) -> bool {
    state.ui.video_window_open
        && !modes.deck_mode
        && is_window_focused
        && CrtFilter::from_u8(state.crt_filter.load(Ordering::Relaxed)) == CrtFilter::Beam
}

fn prepare_pre_surface_frame(state: &mut AppState, ctx: &egui::Context) -> OpenSurfaceSetup {
    let modes = PlayerModeFlags::from_state(state);
    handle_passthrough_and_emulator_hotkeys(state, ctx, &modes);
    let passthrough_active = crate::ocr::overlay::is_input_passthrough_active(state);
    if passthrough_active {
        clear_ocr_and_popup_for_passthrough(state);
    }

    state.poll_gamescope_dma_retry(ctx);
    let is_window_focused = sync_window_focus(state, ctx);
    let beam_lockstep_active = is_beam_lockstep_active(state, &modes, is_window_focused);
    let new_dma_frame_received = poll_gamescope_dma_nonblocking(
        state,
        DmaPollOptions {
            deck_mode: modes.deck_mode,
            beam_lockstep_active,
        },
    );
    handle_manual_ocr_shortcut(state, ctx, modes.deck_mode || passthrough_active);

    OpenSurfaceSetup {
        modes,
        passthrough_active,
        is_window_focused,
        new_dma_frame_received,
        beam_lockstep_active,
    }
}

pub fn draw_video_player(state: &mut AppState, ui: &mut egui::Ui, ctx: &egui::Context) {
    state.ocr.start_worker(Some(ctx.clone()));
    let setup = prepare_pre_surface_frame(state, ctx);

    if !state.ui.video_window_open {
        destroy_replay_gpu_when_closed(state, ui);
        return;
    }

    let (response, frame) = prepare_open_surface_frame(state, ui, ctx, setup);
    if frame.cursor.should_hide_host_cursor() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::None);
    }
    schedule_video_repaints(state, ctx, &frame);
    add_video_surface_paint_callback(state, ui, &frame);
    draw_post_video_overlays(state, ui, ctx, &frame);
    handle_double_click_fullscreen(state, ctx, &response, &frame);
}

fn has_core_system_dialog(state: &AppState) -> bool {
    state.ui.show_quit_dialog
        || state.ui.show_stop_stream_dialog
        || state.ui.show_first_run_dialog
        || (state.config_load_error.is_some() && !state.ui.dismissed_config_error)
        || state.video.fft_mask_window_open
        || state.ui.debug_open
}

fn has_cursor_blocking_dialog(state: &AppState) -> bool {
    has_core_system_dialog(state)
        || state.ps5.is_modal_prompt_open()
        || state.ps5.cant_display_warning
}

fn is_retro_pc_passthrough_active(state: &AppState) -> bool {
    (state.pc98.is_active && state.pc98.passthrough_enabled)
        || (state.pc88.is_active && state.pc88.passthrough_enabled)
}

fn is_overlay_blocking_passthrough_cursor(
    state: &AppState,
    pointer_pos: Option<egui::Pos2>,
    video_rect: egui::Rect,
) -> bool {
    let popup_above_crt = state.dict.popup.is_some() && !state.dict.popup_under_crt;
    let webcam_active = state.webcam.config.enabled
        && (state.webcam.is_dragging || state.webcam.resizing_corner.is_some());
    let whiteboard_active = state.whiteboard.is_interacting()
        || state.whiteboard.contains_pointer(pointer_pos, video_rect);
    has_cursor_blocking_dialog(state) || popup_above_crt || webcam_active || whiteboard_active
}

/// Determines if the retro software mouse pointer should be active.
/// Returns false if CRT filter is off, feature is disabled, mouse is outside
/// the CRT video surface, any system dialog/overlay is open, or if the
/// dictionary popup is active and rendered on top of the CRT filter.
pub fn is_software_mouse_active(state: &AppState, is_on_crt_surface: bool) -> bool {
    if state.twitch.is_roll_active() || is_retro_pc_passthrough_active(state) {
        return false;
    }
    if state
        .gamescope_hook
        .as_ref()
        .is_some_and(|h| h.is_active && h.is_cursor_hidden())
    {
        return false;
    }
    let is_crt_on = CrtFilter::from_u8(state.crt_filter.load(Ordering::Relaxed)) != CrtFilter::Off;
    let popup_above_crt = state.dict.popup.is_some() && !state.dict.popup_under_crt;
    let webcam_active = state.webcam.config.enabled
        && (state.webcam.is_dragging || state.webcam.resizing_corner.is_some());

    is_crt_on
        && state.video.retro_software_mouse
        && is_on_crt_surface
        && !has_cursor_blocking_dialog(state)
        && !popup_above_crt
        && !webcam_active
        && !state.whiteboard.is_interacting()
}

/// Checks if the mouse cursor is hovering over or near the bottom video controls widget.
pub fn is_hovering_video_controls(
    state: &AppState,
    pointer_pos: Option<egui::Pos2>,
    window_rect: egui::Rect,
) -> bool {
    if state.video_player.is_none() {
        return false;
    }
    let bar_height = 46.0;
    let hover_zone = egui::Rect::from_min_max(
        egui::pos2(
            window_rect.min.x,
            (window_rect.max.y - bar_height - 35.0).max(window_rect.min.y),
        ),
        window_rect.max,
    );
    pointer_pos.is_some_and(|pos| hover_zone.contains(pos))
        || state.video_player.as_ref().is_some_and(|p| p.is_seeking)
}

/// Determines if the host OS hardware cursor should be hidden over the video surface
/// while Gamescope passthrough is active (e.g. when the game renders its own software cursor).
pub fn is_passthrough_host_cursor_hidden(
    state: &AppState,
    pointer_pos: Option<egui::Pos2>,
    video_rect: egui::Rect,
    is_hovering_controls: bool,
) -> bool {
    if state.twitch.is_roll_active() || is_hovering_controls {
        return false;
    }
    let retro_pc_passthrough = is_retro_pc_passthrough_active(state);
    let passthrough_on = state
        .gamescope_hook
        .as_ref()
        .is_some_and(|h| h.is_active && h.passthrough_enabled)
        || retro_pc_passthrough;
    if !passthrough_on {
        return false;
    }
    if !retro_pc_passthrough && !pointer_pos.is_some_and(|pos| video_rect.contains(pos)) {
        return false;
    }
    !is_overlay_blocking_passthrough_cursor(state, pointer_pos, video_rect)
}

/// Determines if the real game mouse cursor extracted from Gamescope/X11 should be active.
/// Returns false if Gamescope is inactive, passthrough is off, game cursor is hidden,
/// no cursor image is available, mouse is outside video rect, hovering controls,
/// or if system dialogs are open.
pub fn is_real_game_cursor_active(
    state: &AppState,
    pointer_pos: Option<egui::Pos2>,
    video_rect: egui::Rect,
    is_hovering_controls: bool,
) -> bool {
    let Some(hook) = &state.gamescope_hook else {
        return false;
    };
    if hook.is_cursor_hidden() || hook.cursor_image().is_none() {
        return false;
    }
    is_passthrough_host_cursor_hidden(state, pointer_pos, video_rect, is_hovering_controls)
}

fn styled_video_control_button(icon: &str, font_size: f32) -> egui::Button<'_> {
    egui::Button::new(
        egui::RichText::new(icon)
            .size(font_size)
            .strong()
            .color(egui::Color32::WHITE),
    )
    .fill(egui::Color32::from_rgb(34, 34, 34))
    .stroke(egui::Stroke::new(
        1.0_f32,
        egui::Color32::from_rgb(68, 68, 68),
    ))
    .rounding(egui::Rounding::same(2.0))
}

fn draw_video_time_label(ui: &mut egui::Ui, player: &crate::app::models::VideoPlayerState) {
    let cur_str = crate::video::player::format_time_with_duration(
        player.current_position_secs,
        player.duration_secs,
    );
    let dur_str = crate::video::player::format_time(player.duration_secs);
    ui.label(
        egui::RichText::new(format!("{cur_str} / {dur_str}"))
            .monospace()
            .size(11.5)
            .strong()
            .color(egui::Color32::from_rgb(220, 220, 220)),
    );
}

fn draw_video_transport_buttons(
    ui: &mut egui::Ui,
    player: &mut crate::app::models::VideoPlayerState,
    ctx: &egui::Context,
) {
    let is_paused = player.is_paused;
    let play_pause_icon = if is_paused { "▶" } else { "⏸" };
    let play_pause_tip = if is_paused { "Play (P)" } else { "Pause (P)" };
    if ui
        .add(styled_video_control_button(play_pause_icon, 13.0))
        .on_hover_text(play_pause_tip)
        .clicked()
    {
        let cmd = if is_paused {
            crate::video::player::PlayerCommand::Play
        } else {
            crate::video::player::PlayerCommand::Pause
        };
        let _ = player.command_sender.send(cmd);
        ctx.request_repaint();
    }

    if ui
        .add(styled_video_control_button("⏹", 12.0))
        .on_hover_text("Stop (Reset to beginning)")
        .clicked()
    {
        let _ = player
            .command_sender
            .send(crate::video::player::PlayerCommand::Stop);
        ctx.request_repaint();
    }
    draw_video_time_label(ui, player);
}

fn seek_target_from_pointer(mouse_x: f32, seek_rect: egui::Rect, duration: f64) -> f64 {
    let fraction = ((mouse_x - seek_rect.min.x) / seek_rect.width()).clamp(0.0, 1.0);
    fraction as f64 * duration
}

fn apply_pointer_seek(
    player: &mut crate::app::models::VideoPlayerState,
    seek_rect: egui::Rect,
    mouse_pos: egui::Pos2,
    duration: f64,
) {
    let seek_target = seek_target_from_pointer(mouse_pos.x, seek_rect, duration);
    player.current_position_secs = seek_target;
    let _ = player
        .command_sender
        .send(crate::video::player::PlayerCommand::Seek(seek_target));
}

fn handle_seek_drag_stopped(
    player: &mut crate::app::models::VideoPlayerState,
    seek_rect: egui::Rect,
    seek_resp: &egui::Response,
    ctx: &egui::Context,
) {
    player.is_seeking = false;
    if let Some(mouse_pos) = seek_resp.interact_pointer_pos() {
        apply_pointer_seek(player, seek_rect, mouse_pos, player.duration_secs.max(0.1));
    }
    if player.was_playing_before_scrub {
        let _ = player
            .command_sender
            .send(crate::video::player::PlayerCommand::Play);
    }
    player.was_playing_before_scrub = false;
    ctx.request_repaint();
}

fn handle_seek_bar_input(
    player: &mut crate::app::models::VideoPlayerState,
    seek_rect: egui::Rect,
    seek_resp: &egui::Response,
    ctx: &egui::Context,
) {
    let duration = player.duration_secs.max(0.1);
    if seek_resp.drag_started() {
        player.is_seeking = true;
        player.was_playing_before_scrub = !player.is_paused;
        if player.was_playing_before_scrub {
            let _ = player
                .command_sender
                .send(crate::video::player::PlayerCommand::Pause);
        }
    }
    if seek_resp.dragged() {
        if let Some(mouse_pos) = seek_resp.interact_pointer_pos() {
            apply_pointer_seek(player, seek_rect, mouse_pos, duration);
            ctx.request_repaint();
        }
    }
    if seek_resp.drag_stopped() {
        handle_seek_drag_stopped(player, seek_rect, seek_resp, ctx);
    }
    if seek_resp.clicked() && !seek_resp.dragged() {
        if let Some(mouse_pos) = seek_resp.interact_pointer_pos() {
            apply_pointer_seek(player, seek_rect, mouse_pos, duration);
            ctx.request_repaint();
        }
    }
}

fn paint_seek_bar_hover_tooltip(seek_rect: egui::Rect, seek_resp: &egui::Response, duration: f64) {
    let Some(hover_pos) = seek_resp.hover_pos() else {
        return;
    };
    let hover_secs = seek_target_from_pointer(hover_pos.x, seek_rect, duration);
    seek_resp.clone().on_hover_ui_at_pointer(|ui| {
        ui.label(
            egui::RichText::new(crate::video::player::format_time_with_duration(
                hover_secs, duration,
            ))
            .monospace()
            .size(11.0)
            .color(egui::Color32::WHITE),
        );
    });
}

fn seek_thumb_radius(seek_resp: &egui::Response) -> f32 {
    if seek_resp.dragged() {
        7.0
    } else if seek_resp.hovered() {
        6.0
    } else {
        4.5
    }
}

fn paint_seek_bar_track(
    ui: &egui::Ui,
    seek_rect: egui::Rect,
    seek_resp: &egui::Response,
    progress_fraction: f32,
) {
    let painter = ui.painter();
    let track_center_y = seek_rect.center().y;
    let track_h = if seek_resp.hovered() || seek_resp.dragged() {
        6.0
    } else {
        4.0
    };
    let rounding = egui::Rounding::same(track_h / 2.0);
    let track_rect = egui::Rect::from_min_max(
        egui::pos2(seek_rect.min.x, track_center_y - track_h / 2.0),
        egui::pos2(seek_rect.max.x, track_center_y + track_h / 2.0),
    );
    painter.rect_filled(track_rect, rounding, egui::Color32::from_rgb(55, 55, 55));

    let progress_x = seek_rect.min.x + progress_fraction * seek_rect.width();
    let progress_rect =
        egui::Rect::from_min_max(track_rect.min, egui::pos2(progress_x, track_rect.max.y));
    painter.rect_filled(
        progress_rect,
        rounding,
        egui::Color32::from_rgb(45, 140, 255),
    );
    painter.circle_filled(
        egui::pos2(progress_x, track_center_y),
        seek_thumb_radius(seek_resp),
        egui::Color32::WHITE,
    );
}

fn draw_video_seek_bar(
    ui: &mut egui::Ui,
    player: &mut crate::app::models::VideoPlayerState,
    ctx: &egui::Context,
    seek_width: f32,
) {
    let duration = player.duration_secs.max(0.1);
    let current_pos = player.current_position_secs.clamp(0.0, duration);
    let (seek_rect, seek_resp) =
        ui.allocate_exact_size(egui::vec2(seek_width, 22.0), egui::Sense::click_and_drag());

    handle_seek_bar_input(player, seek_rect, &seek_resp, ctx);
    paint_seek_bar_hover_tooltip(seek_rect, &seek_resp, duration);
    let progress_fraction = (current_pos / duration).clamp(0.0, 1.0) as f32;
    paint_seek_bar_track(ui, seek_rect, &seek_resp, progress_fraction);
}

fn draw_exit_video_button(ui: &mut egui::Ui, width: f32) -> bool {
    let exit_btn = egui::Button::new(
        egui::RichText::new("Stop & Exit")
            .size(10.5)
            .color(egui::Color32::from_rgb(255, 180, 180)),
    )
    .fill(egui::Color32::from_rgb(60, 20, 20))
    .stroke(egui::Stroke::new(
        1.0_f32,
        egui::Color32::from_rgb(100, 30, 30),
    ))
    .rounding(egui::Rounding::same(2.0));

    ui.add_sized([width, 22.0], exit_btn)
        .on_hover_text("Exit video player and return to main controls")
        .clicked()
}

fn draw_video_controls_bar_contents(
    ui: &mut egui::Ui,
    player: &mut crate::app::models::VideoPlayerState,
    ctx: &egui::Context,
    bar_width: f32,
) -> bool {
    let mut should_stop = false;
    ui.set_min_width((bar_width - 28.0).max(0.0));
    ui.set_max_width((bar_width - 28.0).max(0.0));
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(10.0, 0.0);
        draw_video_transport_buttons(ui, player, ctx);

        let exit_btn_width = 85.0;
        let item_spacing = ui.spacing().item_spacing.x;
        let seek_width = (ui.available_width() - exit_btn_width - item_spacing).max(60.0);
        draw_video_seek_bar(ui, player, ctx, seek_width);
        if draw_exit_video_button(ui, exit_btn_width) {
            should_stop = true;
        }
    });
    should_stop
}

fn video_controls_bar_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(egui::Color32::from_rgba_unmultiplied(16, 16, 16, 235))
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(50, 50, 50),
        ))
        .inner_margin(egui::Margin::symmetric(14.0, 8.0))
}

/// Draws the auto-hiding playback control widget with scrub bar, play, pause, and stop buttons.
pub fn draw_video_file_controls(
    state: &mut AppState,
    _ui: &mut egui::Ui,
    ctx: &egui::Context,
    screen_rect: egui::Rect,
) {
    let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
    if !is_hovering_video_controls(state, pointer_pos, screen_rect) {
        return;
    }
    let Some(ref mut player) = state.video_player else {
        return;
    };

    let bar_rect = egui::Rect::from_min_max(
        egui::pos2(screen_rect.min.x, screen_rect.max.y - 46.0),
        egui::pos2(screen_rect.max.x, screen_rect.max.y),
    );
    let mut should_stop = false;

    egui::Area::new(egui::Id::new("video_file_bottom_bar"))
        .order(egui::Order::Foreground)
        .fixed_pos(bar_rect.min)
        .show(ctx, |ui| {
            ui.set_min_width(bar_rect.width());
            ui.set_max_width(bar_rect.width());
            video_controls_bar_frame().show(ui, |ui| {
                should_stop = draw_video_controls_bar_contents(ui, player, ctx, bar_rect.width());
            });
        });

    if should_stop {
        state.stop_stream(ctx);
    }
}

fn format_roll_countdown(rem_secs: f64) -> String {
    let mins = (rem_secs / 60.0).floor() as u64;
    let secs = (rem_secs % 60.0).floor() as u64;
    format!("{mins:02}:{secs:02}")
}

fn paint_roll_badge_frame(painter: &egui::Painter, badge_rect: egui::Rect) {
    painter.rect_filled(
        badge_rect,
        egui::Rounding::same(6.0),
        egui::Color32::from_rgba_premultiplied(16, 18, 24, 230),
    );
    painter.rect_stroke(
        badge_rect,
        egui::Rounding::same(6.0),
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(240, 160, 32)),
    );
    let dot_center = egui::pos2(badge_rect.left() + 14.0, badge_rect.top() + 13.0);
    painter.circle_filled(dot_center, 3.5, egui::Color32::from_rgb(240, 160, 32));
}

/// Renders a local-only countdown badge over the video preview on Order::Debug.
/// This executes after the broadcast capture layer (Order::Tooltip), ensuring that the
/// countdown timer is visible to the streamer in preview but NEVER broadcast to Twitch.
fn draw_roll_counter_preview(
    ctx: &egui::Context,
    player_rect: egui::Rect,
    rem_secs: f64,
    label_text: &str,
) {
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Debug,
        egui::Id::new("preroll_countdown_preview"),
    ));
    let badge_width = 140.0;
    let badge_height = 42.0;
    let margin = 16.0;
    let badge_rect = egui::Rect::from_min_size(
        egui::pos2(
            player_rect.right() - badge_width - margin,
            player_rect.top() + margin,
        ),
        egui::vec2(badge_width, badge_height),
    );

    paint_roll_badge_frame(&painter, badge_rect);
    painter.text(
        egui::pos2(badge_rect.left() + 24.0, badge_rect.top() + 13.0),
        egui::Align2::LEFT_CENTER,
        label_text,
        egui::FontId::monospace(9.0),
        egui::Color32::from_gray(190),
    );
    painter.text(
        egui::pos2(badge_rect.center().x, badge_rect.bottom() - 13.0),
        egui::Align2::CENTER_CENTER,
        format_roll_countdown(rem_secs),
        egui::FontId::monospace(16.0),
        egui::Color32::from_rgb(255, 255, 255),
    );
}

#[derive(Clone, Copy)]
struct GamescopeInputSurface {
    video_rect: egui::Rect,
    target_res: (u32, u32),
    is_cursor_hidden: bool,
}

fn map_pointer_to_gamescope(
    pos: egui::Pos2,
    video_rect: egui::Rect,
    target_res: (u32, u32),
) -> (f64, f64) {
    let rel_x = ((pos.x - video_rect.min.x) / video_rect.width()).clamp(0.0, 1.0);
    let rel_y = ((pos.y - video_rect.min.y) / video_rect.height()).clamp(0.0, 1.0);
    (
        rel_x as f64 * target_res.0 as f64,
        rel_y as f64 * target_res.1 as f64,
    )
}

fn forward_gamescope_pointer_motion(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    ctx: &egui::Context,
    surface: GamescopeInputSurface,
) {
    if surface.is_cursor_hidden {
        // Under CursorGrab::Locked, egui's pointer position is frozen so pointer.delta() is (0,0).
        // The raw movement is reported via pointer.motion() (fed by DeviceEvent::MouseMotion).
        let raw_motion = ctx.input(|i| {
            i.pointer
                .motion()
                .filter(|m| m.x != 0.0 || m.y != 0.0)
                .unwrap_or_else(|| i.pointer.delta())
        });
        if raw_motion.x != 0.0 || raw_motion.y != 0.0 {
            let scale_x = surface.target_res.0 as f64 / surface.video_rect.width().max(1.0) as f64;
            let scale_y = surface.target_res.1 as f64 / surface.video_rect.height().max(1.0) as f64;
            client
                .send_pointer_motion(raw_motion.x as f64 * scale_x, raw_motion.y as f64 * scale_y);
        }
        return;
    }

    // Standard mode (Slay the Spire 2, RPGs, strategy): stream absolute coordinates on hover/drag.
    let is_any_button_down = ctx.input(|i| i.pointer.any_down());
    let Some(pos) = ctx.input(|i| i.pointer.latest_pos()) else {
        return;
    };
    if surface.video_rect.contains(pos) || is_any_button_down {
        let (gs_x, gs_y) = map_pointer_to_gamescope(pos, surface.video_rect, surface.target_res);
        client.send_pointer_motion_absolute(gs_x, gs_y);
    }
}

fn forward_gamescope_modifiers(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    ctx: &egui::Context,
    prev: &mut egui::Modifiers,
) {
    let current = ctx.input(|i| i.modifiers);
    let pairs = [
        (42u32, current.shift, prev.shift),
        (29u32, current.ctrl, prev.ctrl),
        (56u32, current.alt, prev.alt),
        (125u32, current.mac_cmd, prev.mac_cmd),
    ];
    for (code, now_down, was_down) in pairs {
        if now_down != was_down {
            client.send_key(code, now_down);
        }
    }
    *prev = current;
}

fn pointer_button_to_evdev(button: egui::PointerButton) -> u32 {
    match button {
        egui::PointerButton::Primary => crate::gamescope::input::BTN_LEFT,
        egui::PointerButton::Secondary => crate::gamescope::input::BTN_RIGHT,
        egui::PointerButton::Middle => crate::gamescope::input::BTN_MIDDLE,
        _ => crate::gamescope::input::BTN_LEFT,
    }
}

fn forward_gamescope_pointer_button(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    surface: GamescopeInputSurface,
    pos: egui::Pos2,
    button_press: (egui::PointerButton, bool),
) {
    let (button, pressed) = button_press;
    let btn_code = pointer_button_to_evdev(button);
    if surface.is_cursor_hidden || !pressed {
        client.send_button(btn_code, pressed);
        return;
    }
    if surface.video_rect.contains(pos) {
        let (gs_x, gs_y) = map_pointer_to_gamescope(pos, surface.video_rect, surface.target_res);
        client.send_pointer_motion_absolute(gs_x, gs_y);
        client.send_button(btn_code, true);
    }
}

fn forward_gamescope_scroll(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    ctx: &egui::Context,
    surface: GamescopeInputSurface,
    scroll: (egui::MouseWheelUnit, egui::Vec2),
) {
    let (unit, delta) = scroll;
    let is_hovered = ctx
        .input(|i| i.pointer.latest_pos())
        .is_some_and(|pos| surface.video_rect.contains(pos));
    if !surface.is_cursor_hidden && !is_hovered {
        return;
    }
    // Gamescope passes (dy * 120.0) as discrete units to wlr_seat_pointer_notify_axis.
    // In Wayland/libei, positive dy is scroll DOWN; in egui, delta.y > 0 is scroll UP.
    let (scroll_x, scroll_y) = match unit {
        egui::MouseWheelUnit::Line => (delta.x as f64, -delta.y as f64),
        egui::MouseWheelUnit::Point => (delta.x as f64 / 50.0, -delta.y as f64 / 50.0),
        egui::MouseWheelUnit::Page => (delta.x as f64 * 5.0, -delta.y as f64 * 5.0),
    };
    client.send_scroll(scroll_x, scroll_y);
}

fn forward_gamescope_event(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    ctx: &egui::Context,
    surface: GamescopeInputSurface,
    event: &egui::Event,
) {
    match *event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            ..
        } => forward_gamescope_pointer_button(client, surface, pos, (button, pressed)),
        egui::Event::MouseWheel { unit, delta, .. } => {
            forward_gamescope_scroll(client, ctx, surface, (unit, delta));
        }
        egui::Event::Key {
            key,
            pressed,
            modifiers,
            ..
        } => {
            if key == egui::Key::Tab && modifiers.shift {
                return;
            }
            if let Some(code) = crate::gamescope::input::egui_key_to_evdev(key) {
                client.send_key(code, pressed);
            }
        }
        _ => {}
    }
}

/// Forwards pointer, button, scroll, keyboard, and modifier inputs to Gamescope virtual input via libei.
pub fn forward_gamescope_inputs(
    hook: &mut crate::gamescope::GamescopeHookState,
    ctx: &egui::Context,
    video_rect: egui::Rect,
    target_res: (u32, u32),
) {
    if !hook.is_active || !hook.passthrough_enabled {
        return;
    }
    let surface = GamescopeInputSurface {
        video_rect,
        target_res,
        is_cursor_hidden: hook.is_cursor_hidden(),
    };
    let Some(client) = &mut hook.input_client else {
        return;
    };

    // Ensure incoming EIS events (seat added, device resumed, etc.) are processed
    client.dispatch();
    forward_gamescope_pointer_motion(client, ctx, surface);
    forward_gamescope_modifiers(client, ctx, &mut hook.prev_modifiers);

    let events = ctx.input(|i| i.events.clone());
    for event in &events {
        forward_gamescope_event(client, ctx, surface, event);
    }
    client.dispatch();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn test_is_software_mouse_active_conditions() {
        let mut state = AppState::default();
        state.video.retro_software_mouse = true;
        state.crt_filter.store(1, Ordering::Relaxed); // Lottes CRT

        // Normal case on CRT surface
        assert!(is_software_mouse_active(&state, true));
        // Off CRT surface
        assert!(!is_software_mouse_active(&state, false));

        // CRT filter turned off
        state.crt_filter.store(0, Ordering::Relaxed);
        assert!(!is_software_mouse_active(&state, true));
        state.crt_filter.store(1, Ordering::Relaxed);

        // Feature toggle disabled
        state.video.retro_software_mouse = false;
        assert!(!is_software_mouse_active(&state, true));
        state.video.retro_software_mouse = true;

        // Modal / system dialogs restore hardware cursor
        state.ui.show_quit_dialog = true;
        assert!(!is_software_mouse_active(&state, true));
        state.ui.show_quit_dialog = false;

        state.ui.show_stop_stream_dialog = true;
        assert!(!is_software_mouse_active(&state, true));
        state.ui.show_stop_stream_dialog = false;

        state.ui.show_first_run_dialog = true;
        assert!(!is_software_mouse_active(&state, true));
        state.ui.show_first_run_dialog = false;

        state.config_load_error = Some("corrupt config".into());
        state.ui.dismissed_config_error = false;
        assert!(!is_software_mouse_active(&state, true));
        state.ui.dismissed_config_error = true;
        assert!(is_software_mouse_active(&state, true));

        state.video.fft_mask_window_open = true;
        assert!(!is_software_mouse_active(&state, true));
        state.video.fft_mask_window_open = false;

        state.ui.debug_open = true;
        assert!(!is_software_mouse_active(&state, true));
        state.ui.debug_open = false;

        // Dictionary popup interactions
        state.dict.popup = Some(crate::dict::DictPopupState {
            matched_term: "test".into(),
            source_text: "test".into(),
            char_range: (0, 4),
            box_rect: egui::Rect::ZERO,
            word_rect: egui::Rect::ZERO,
            extra_word_rects: Vec::new(),
            entries: Vec::new(),
            popup_rect: None,
            is_popup_hovered: false,
            last_hover_time: std::time::Instant::now(),
            last_word_hover_time: std::time::Instant::now(),
            child: None,
        });

        // Popup active ON TOP of CRT -> software mouse disabled (hardware cursor shown)
        state.dict.popup_under_crt = false;
        assert!(!is_software_mouse_active(&state, true));

        // Popup active UNDER CRT -> software mouse remains active
        state.dict.popup_under_crt = true;
        assert!(is_software_mouse_active(&state, true));

        // Gamescope hook interactions:
        state.gamescope_hook = Some(crate::gamescope::GamescopeHookState {
            is_active: true,
            passthrough_enabled: true,
            ..Default::default()
        });
        // Active in standard passthrough mode
        assert!(is_software_mouse_active(&state, true));

        // Active in input-paused mode (passthrough disabled)
        if let Some(h) = &mut state.gamescope_hook {
            h.passthrough_enabled = false;
        }
        assert!(is_software_mouse_active(&state, true));
    }

    #[test]
    fn test_is_hovering_video_controls() {
        let mut state = AppState::default();
        let window_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 480.0));

        // When no video player active, always false
        assert!(!is_hovering_video_controls(
            &state,
            Some(egui::pos2(320.0, 460.0)),
            window_rect
        ));

        // When video player is active
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        state.video_player = Some(crate::app::models::VideoPlayerState {
            file_path: std::path::PathBuf::from("test.mp4"),
            duration_secs: 100.0,
            current_position_secs: 10.0,
            is_paused: false,
            is_eof: false,
            is_seeking: false,
            was_playing_before_scrub: false,
            command_sender: cmd_tx,
            position_us: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            is_paused_shared: Arc::new(AtomicBool::new(false)),
            is_eof_shared: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            file_width: 640,
            file_height: 480,
            player_thread: None,
        });

        // Near top/middle of screen -> false
        assert!(!is_hovering_video_controls(
            &state,
            Some(egui::pos2(320.0, 240.0)),
            window_rect
        ));
        assert!(!is_hovering_video_controls(
            &state,
            Some(egui::pos2(320.0, 100.0)),
            window_rect
        ));

        // Near bottom of screen within hover zone -> true
        assert!(is_hovering_video_controls(
            &state,
            Some(egui::pos2(320.0, 460.0)),
            window_rect
        ));
        assert!(is_hovering_video_controls(
            &state,
            Some(egui::pos2(320.0, 440.0)),
            window_rect
        ));

        // When actively seeking/dragging, remains true even if cursor moves away
        if let Some(ref mut p) = state.video_player {
            p.is_seeking = true;
        }
        assert!(is_hovering_video_controls(
            &state,
            Some(egui::pos2(320.0, 100.0)),
            window_rect
        ));
        assert!(is_hovering_video_controls(&state, None, window_rect));
    }

    #[test]
    fn test_real_game_cursor_and_precedence() {
        let mut state = AppState::default();
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let cursor_pos = Some(egui::pos2(960.0, 540.0));

        let dummy_cursor = crate::gamescope::x11_cursor::GameCursorImage {
            width: 32,
            height: 32,
            xhot: 0,
            yhot: 0,
            cursor_serial: 1,
            rgba_pixels: vec![255; 32 * 32 * 4],
        };

        // 1. Without Gamescope hook -> real cursor inactive
        assert!(!is_real_game_cursor_active(
            &state, cursor_pos, video_rect, false
        ));

        // 2. Set up Gamescope hook with visible cursor image
        let monitor = crate::gamescope::x11_cursor::GamescopeX11CursorMonitor::dummy_for_test(
            false,
            Some(dummy_cursor.clone()),
        );
        state.gamescope_hook = Some(crate::gamescope::GamescopeHookState {
            is_active: true,
            passthrough_enabled: true,
            x11_cursor_monitor: Some(monitor),
            ..Default::default()
        });

        // Real cursor should be active in normal playback
        assert!(is_real_game_cursor_active(
            &state, cursor_pos, video_rect, false
        ));

        // When mouse is hovering controls -> inactive
        assert!(!is_real_game_cursor_active(
            &state, cursor_pos, video_rect, true
        ));

        // When mouse is outside video rect -> inactive
        assert!(!is_real_game_cursor_active(
            &state,
            Some(egui::pos2(2000.0, 500.0)),
            video_rect,
            false
        ));
        assert!(!is_real_game_cursor_active(&state, None, video_rect, false));

        // When passthrough is disabled -> inactive
        if let Some(h) = &mut state.gamescope_hook {
            h.passthrough_enabled = false;
        }
        assert!(!is_real_game_cursor_active(
            &state, cursor_pos, video_rect, false
        ));
        if let Some(h) = &mut state.gamescope_hook {
            h.passthrough_enabled = true;
        }

        // When cursor is hidden by game (camera rotation / mouselook) -> inactive
        if let Some(h) = &state.gamescope_hook {
            if let Some(m) = &h.x11_cursor_monitor {
                m.set_hidden_for_test(true);
            }
        }
        assert!(!is_real_game_cursor_active(
            &state, cursor_pos, video_rect, false
        ));
        if let Some(h) = &state.gamescope_hook {
            if let Some(m) = &h.x11_cursor_monitor {
                m.set_hidden_for_test(false);
            }
        }
        assert!(is_real_game_cursor_active(
            &state, cursor_pos, video_rect, false
        ));

        // When system dialog is open -> inactive
        state.ui.show_quit_dialog = true;
        assert!(!is_real_game_cursor_active(
            &state, cursor_pos, video_rect, false
        ));
        state.ui.show_quit_dialog = false;

        // PRECEDENCE TESTS:
        // Rule: If retro mouse is enabled AND CRT filters are enabled, retro mouse takes precedence.
        // Otherwise, render the real mouse.

        let is_on_crt_surface = true;
        let is_hovering_controls = false;
        let is_window_focused = true;

        // Case A: Retro mouse enabled + CRT enabled (Lottes)
        state.video.retro_software_mouse = true;
        state.crt_filter.store(1, Ordering::Relaxed);
        let software_mouse_active =
            is_software_mouse_active(&state, is_on_crt_surface) && !is_hovering_controls;
        let real_mouse_active = !software_mouse_active
            && is_window_focused
            && is_real_game_cursor_active(&state, cursor_pos, video_rect, is_hovering_controls);
        assert!(software_mouse_active, "Retro mouse must be active");
        assert!(
            !real_mouse_active,
            "Retro mouse must take precedence over real mouse"
        );

        // Case B: Retro mouse disabled + CRT enabled (Lottes)
        state.video.retro_software_mouse = false;
        state.crt_filter.store(1, Ordering::Relaxed);
        let software_mouse_active =
            is_software_mouse_active(&state, is_on_crt_surface) && !is_hovering_controls;
        let real_mouse_active = !software_mouse_active
            && is_window_focused
            && is_real_game_cursor_active(&state, cursor_pos, video_rect, is_hovering_controls);
        assert!(!software_mouse_active, "Retro mouse must be inactive");
        assert!(
            real_mouse_active,
            "Real mouse must be active when retro mouse is disabled"
        );

        // Case C: Retro mouse enabled + CRT filter OFF
        state.video.retro_software_mouse = true;
        state.crt_filter.store(0, Ordering::Relaxed);
        let software_mouse_active =
            is_software_mouse_active(&state, is_on_crt_surface) && !is_hovering_controls;
        let real_mouse_active = !software_mouse_active
            && is_window_focused
            && is_real_game_cursor_active(&state, cursor_pos, video_rect, is_hovering_controls);
        assert!(
            !software_mouse_active,
            "Retro mouse must be inactive when CRT is off"
        );
        assert!(
            real_mouse_active,
            "Real mouse must be active when CRT is off"
        );

        // Case D: Retro mouse disabled + CRT filter OFF
        state.video.retro_software_mouse = false;
        state.crt_filter.store(0, Ordering::Relaxed);
        let software_mouse_active =
            is_software_mouse_active(&state, is_on_crt_surface) && !is_hovering_controls;
        let real_mouse_active = !software_mouse_active
            && is_window_focused
            && is_real_game_cursor_active(&state, cursor_pos, video_rect, is_hovering_controls);
        assert!(!software_mouse_active, "Retro mouse must be inactive");
        assert!(real_mouse_active, "Real mouse must be active");

        // Case E: Camera rotation mode (cursor hidden)
        if let Some(h) = &state.gamescope_hook {
            if let Some(m) = &h.x11_cursor_monitor {
                m.set_hidden_for_test(true);
            }
        }
        state.video.retro_software_mouse = true;
        state.crt_filter.store(1, Ordering::Relaxed);
        let software_mouse_active =
            is_software_mouse_active(&state, is_on_crt_surface) && !is_hovering_controls;
        let real_mouse_active = !software_mouse_active
            && is_window_focused
            && is_real_game_cursor_active(&state, cursor_pos, video_rect, is_hovering_controls);
        assert!(
            !software_mouse_active,
            "Retro mouse must NOT render during camera rotation"
        );
        assert!(
            !real_mouse_active,
            "Real mouse must NOT render during camera rotation"
        );
        assert!(
            is_passthrough_host_cursor_hidden(&state, cursor_pos, video_rect, is_hovering_controls),
            "Host hardware cursor must be hidden over video_rect during active passthrough"
        );

        // Case F: Game renders its own software cursor without an X11 cursor monitor
        if let Some(h) = &mut state.gamescope_hook {
            h.x11_cursor_monitor = None;
            h.passthrough_enabled = true;
        }
        assert!(
            is_passthrough_host_cursor_hidden(&state, cursor_pos, video_rect, false),
            "Host hardware cursor must be hidden in passthrough mode even without X11 cursor image"
        );
        if let Some(h) = &mut state.gamescope_hook {
            h.passthrough_enabled = false;
        }
        assert!(
            !is_passthrough_host_cursor_hidden(&state, cursor_pos, video_rect, false),
            "Host hardware cursor must be restored when passthrough is paused"
        );
    }

    #[test]
    fn test_resolve_paint_crt_filter_keeps_beam_for_steady_state_screenshots() {
        // When capturing a screenshot, Beam stays Beam (rendered via `as_steady_state_capture`)
        // so brightness, gamma, curvature, scanlines, mask, and halation match live Beam mode.
        for filter in [
            CrtFilter::Off,
            CrtFilter::Lottes,
            CrtFilter::Halo,
            CrtFilter::Beam,
        ] {
            assert_eq!(resolve_paint_crt_filter(filter, true), filter);
            assert_eq!(resolve_paint_crt_filter(filter, false), filter);
        }

        let mut state = AppState::default();
        state.beam.gain_vs_blur = 0.55;
        state.beam.brightboost = 1.15;
        let params = video::gpu::ShaderParams::from_state(&state);
        let halo_params = video::gpu::HaloShaderParams::from_state(&state);
        let beam_params = video::gpu::BeamShaderParams::from_state(&state);
        let capture_beam_params = beam_params.as_steady_state_capture();
        let (_, _, beam_type) = crt_geometry_for_filter(
            resolve_paint_crt_filter(CrtFilter::Beam, true),
            &params,
            &halo_params,
            &capture_beam_params,
        );
        assert_eq!(beam_type, 3);
        assert!(capture_beam_params.steady_state_one_shot);
        assert_eq!(capture_beam_params.frames_per_hz, 1.0);
        assert_eq!(capture_beam_params.scan_direction, 0);
        assert_eq!(capture_beam_params.gain_vs_blur, 0.55);
        assert_eq!(capture_beam_params.brightboost, 1.15);
    }
}
