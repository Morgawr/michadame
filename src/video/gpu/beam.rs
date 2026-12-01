use super::geometry::TexDims;
use super::params::BeamShaderParams;
use super::programs::{
    bind_fbo_color_texture, compile_program, configure_tex_2d_sampling, create_fullscreen_quad,
    ShaderSourcePair, FS_BLIT, FS_CRT_BEAM, FS_CRT_BEAM_MASK, VS_SRC,
};
use crate::video::types::ScalerFilter;
use eframe::glow::{self, HasContext};

/// Per-frame target and surface geometry passed to `BeamRenderer::paint`.
#[derive(Clone, Copy, Debug)]
pub struct BeamPaintTarget {
    pub input_texture: glow::Texture,
    pub input_res: TexDims,
    pub output_size: (f32, f32),
    pub scissor_enabled: bool,
    pub target_fbo: Option<glow::Framebuffer>,
}

/// CRT sub-frame timing inputs shared between `compute_crt_hz_counter` and `compute_crt_raster_pos`.
#[derive(Clone, Copy, Debug)]
pub struct CrtRasterTiming {
    pub i_frame: i32,
    pub fps_divisor: f32,
    pub effective_frames_per_hz: f32,
}

struct BeamPrograms {
    beam: glow::Program,
    mask: glow::Program,
    copy: glow::Program,
}

impl BeamPrograms {
    unsafe fn compile(gl: &glow::Context) -> Self {
        let beam = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_CRT_BEAM,
            },
        );
        let mask = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_CRT_BEAM_MASK,
            },
        );
        let copy = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_BLIT,
            },
        );
        let progs = Self { beam, mask, copy };
        progs.bind_samplers(gl);
        progs
    }

    unsafe fn bind_samplers(&self, gl: &glow::Context) {
        gl.use_program(Some(self.beam));
        gl.uniform_1_i32(gl.get_uniform_location(self.beam, "frame_curr").as_ref(), 0);
        gl.uniform_1_i32(
            gl.get_uniform_location(self.beam, "frame_prev1").as_ref(),
            1,
        );
        gl.uniform_1_i32(
            gl.get_uniform_location(self.beam, "frame_prev2").as_ref(),
            2,
        );
        gl.use_program(Some(self.mask));
        gl.uniform_1_i32(
            gl.get_uniform_location(self.mask, "beam_texture").as_ref(),
            0,
        );
        gl.use_program(Some(self.copy));
        gl.uniform_1_i32(gl.get_uniform_location(self.copy, "u_texture").as_ref(), 0);
        gl.use_program(None);
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.beam);
        gl.delete_program(self.mask);
        gl.delete_program(self.copy);
    }
}

struct BeamStage1Uniforms {
    output_res: Option<glow::UniformLocation>,
    source_size: Option<glow::UniformLocation>,
    background_color: Option<glow::UniformLocation>,
    horizontal_stretch: Option<glow::UniformLocation>,
    vibrance: Option<glow::UniformLocation>,
    scaler_filter: Option<glow::UniformLocation>,
    border_crop: Option<glow::UniformLocation>,
    iframe: Option<glow::UniformLocation>,
    frames_per_hz: Option<glow::UniformLocation>,
    gamma: Option<glow::UniformLocation>,
    gain_vs_blur: Option<glow::UniformLocation>,
    fps_divisor: Option<glow::UniformLocation>,
    lcd_anti_retention: Option<glow::UniformLocation>,
    lcd_slew: Option<glow::UniformLocation>,
    scan_direction: Option<glow::UniformLocation>,
    splitscreen: Option<glow::UniformLocation>,
    splitscreen_x: Option<glow::UniformLocation>,
    splitscreen_y: Option<glow::UniformLocation>,
    splitscreen_border_px: Option<glow::UniformLocation>,
    splitscreen_match_brightness: Option<glow::UniformLocation>,
    h_sharp: Option<glow::UniformLocation>,
    brightboost: Option<glow::UniformLocation>,
}

impl BeamStage1Uniforms {
    unsafe fn from_program(gl: &glow::Context, prog: glow::Program) -> Self {
        let loc = |name| gl.get_uniform_location(prog, name);
        Self {
            output_res: loc("outputResolution"),
            source_size: loc("source_size"),
            background_color: loc("background_color"),
            horizontal_stretch: loc("horizontal_stretch"),
            vibrance: loc("vibrance"),
            scaler_filter: loc("scaler_filter"),
            border_crop: loc("border_crop"),
            iframe: loc("iFrame"),
            frames_per_hz: loc("frames_per_hz"),
            gamma: loc("gamma"),
            gain_vs_blur: loc("gain_vs_blur"),
            fps_divisor: loc("fps_divisor"),
            lcd_anti_retention: loc("lcd_anti_retention"),
            lcd_slew: loc("lcd_inversion_compensation_slew"),
            scan_direction: loc("scan_direction"),
            splitscreen: loc("splitscreen"),
            splitscreen_x: loc("splitscreen_x"),
            splitscreen_y: loc("splitscreen_y"),
            splitscreen_border_px: loc("splitscreen_border_px"),
            splitscreen_match_brightness: loc("splitscreen_match_brightness"),
            h_sharp: loc("h_sharp"),
            brightboost: loc("brightboost"),
        }
    }
}

struct BeamStage2Uniforms {
    output_res: Option<glow::UniformLocation>,
    source_size: Option<glow::UniformLocation>,
    background_color: Option<glow::UniformLocation>,
    horizontal_stretch: Option<glow::UniformLocation>,
    border_crop: Option<glow::UniformLocation>,
    gamma: Option<glow::UniformLocation>,
    post_gain: Option<glow::UniformLocation>,
    curvature: Option<glow::UniformLocation>,
    warp_x: Option<glow::UniformLocation>,
    warp_y: Option<glow::UniformLocation>,
    corner_size: Option<glow::UniformLocation>,
    screen_scale: Option<glow::UniformLocation>,
    scanline_strength: Option<glow::UniformLocation>,
    beam_min: Option<glow::UniformLocation>,
    beam_max: Option<glow::UniformLocation>,
    shadow_mask: Option<glow::UniformLocation>,
    mask_strength: Option<glow::UniformLocation>,
    mask_size: Option<glow::UniformLocation>,
    mask_cutoff: Option<glow::UniformLocation>,
    slot_mask: Option<glow::UniformLocation>,
    double_slot: Option<glow::UniformLocation>,
    smooth_mask: Option<glow::UniformLocation>,
    halation: Option<glow::UniformLocation>,
}

impl BeamStage2Uniforms {
    unsafe fn from_program(gl: &glow::Context, prog: glow::Program) -> Self {
        let loc = |name| gl.get_uniform_location(prog, name);
        Self {
            output_res: loc("outputResolution"),
            source_size: loc("source_size"),
            background_color: loc("background_color"),
            horizontal_stretch: loc("horizontal_stretch"),
            border_crop: loc("border_crop"),
            gamma: loc("gamma"),
            post_gain: loc("post_gain"),
            curvature: loc("curvature"),
            warp_x: loc("warp_x"),
            warp_y: loc("warp_y"),
            corner_size: loc("corner_size"),
            screen_scale: loc("screen_scale"),
            scanline_strength: loc("scanline_strength"),
            beam_min: loc("beam_min"),
            beam_max: loc("beam_max"),
            shadow_mask: loc("shadow_mask"),
            mask_strength: loc("mask_strength"),
            mask_size: loc("mask_size"),
            mask_cutoff: loc("mask_cutoff"),
            slot_mask: loc("slot_mask"),
            double_slot: loc("double_slot"),
            smooth_mask: loc("smooth_mask"),
            halation: loc("halation"),
        }
    }
}

#[derive(Clone, Copy)]
struct BeamPassInput {
    curr_tex: glow::Texture,
    prev1_tex: glow::Texture,
    prev2_tex: glow::Texture,
    i_frame: i32,
    frames_per_hz: f32,
    fps_divisor: f32,
    lcd_anti_retention: i32,
    scan_direction: i32,
}

#[derive(Clone, Copy)]
struct Stage1DrawCtx {
    input: BeamPassInput,
    in_res: TexDims,
    tube_res: TexDims,
}

#[derive(Clone, Copy)]
struct Stage2DrawCtx {
    in_res: TexDims,
    out_res: TexDims,
    scissor_enabled: bool,
    target_fbo: Option<glow::Framebuffer>,
}

#[derive(Clone, Copy)]
struct RollingTimingConfig {
    effective_fph: f32,
    fps_divisor: f32,
    override_frame: Option<i32>,
}

#[derive(Clone, Copy)]
struct Rgba16fTargetSpec {
    tex: glow::Texture,
    fbo: glow::Framebuffer,
    size: TexDims,
    filter: u32,
}

#[derive(Clone, Copy)]
struct HistoryLatchCtx {
    input_texture: glow::Texture,
    in_res: TexDims,
    crt_hz_counter: i64,
    wraps_this_subframe: bool,
}

fn scaler_gl_filter(scaler_filter: u8) -> u32 {
    if scaler_filter == ScalerFilter::Point as u8 {
        glow::NEAREST
    } else {
        glow::LINEAR
    }
}

fn compute_beam_tube_size(in_res: TexDims, out_res: TexDims, params: &BeamShaderParams) -> TexDims {
    let stretch = if params.horizontal_stretch.is_finite() && params.horizontal_stretch > 0.0 {
        params.horizontal_stretch
    } else {
        1.0
    };
    let video_aspect = (in_res.width as f32 * stretch) / (in_res.height as f32);
    let output_aspect = (out_res.width as f32) / (out_res.height as f32);
    let (scale_x, scale_y) = if video_aspect > output_aspect {
        (1.0, output_aspect / video_aspect.max(1e-6))
    } else {
        (video_aspect / output_aspect.max(1e-6), 1.0)
    };
    let zoom = params.screen_scale.clamp(50.0, 100.0) / 100.0;
    TexDims {
        width: ((out_res.width as f32 * scale_x * zoom).round() as u32).clamp(1, out_res.width),
        height: ((out_res.height as f32 * scale_y * zoom).round() as u32).clamp(1, out_res.height),
    }
}

fn compute_mask_post_gain(params: &BeamShaderParams) -> f32 {
    let gvb = params.gain_vs_blur.clamp(0.01, 1.0);
    let bb = params.brightboost.clamp(0.5, 2.5);
    let eff_gain = (gvb * bb).clamp(0.01, 1.0);
    (gvb * bb) / eff_gain
}

pub struct BeamRenderer {
    progs: BeamPrograms,
    stage1_u: BeamStage1Uniforms,
    stage2_u: BeamStage2Uniforms,

    cycle_fbos: [glow::Framebuffer; 3],
    cycle_textures: [glow::Texture; 3],
    beam_fbo: glow::Framebuffer,
    beam_texture: glow::Texture,
    vertex_array: glow::VertexArray,
    vbo: glow::Buffer,

    head_idx: usize,
    curr_cycle_started: bool,
    last_crt_hz_counter: Option<i64>,
    frame_counter: i32,
    history_initialized: bool,
    last_input_size: TexDims,
    last_beam_output_size: TexDims,
    last_scaler_filter: Option<u8>,
    last_effective_fph: f32,
    last_fps_divisor: f32,
    last_override_active: bool,
}

impl BeamRenderer {
    pub fn new(gl: &glow::Context) -> Self {
        unsafe {
            let progs = BeamPrograms::compile(gl);
            let stage1_u = BeamStage1Uniforms::from_program(gl, progs.beam);
            let stage2_u = BeamStage2Uniforms::from_program(gl, progs.mask);
            let (vertex_array, vbo) = create_fullscreen_quad(gl);

            Self {
                progs,
                stage1_u,
                stage2_u,
                cycle_fbos: std::array::from_fn(|_| gl.create_framebuffer().unwrap()),
                cycle_textures: std::array::from_fn(|_| gl.create_texture().unwrap()),
                beam_fbo: gl.create_framebuffer().unwrap(),
                beam_texture: gl.create_texture().unwrap(),
                vertex_array,
                vbo,
                head_idx: 0,
                curr_cycle_started: false,
                last_crt_hz_counter: None,
                frame_counter: 0,
                history_initialized: false,
                last_input_size: TexDims::default(),
                last_beam_output_size: TexDims::default(),
                last_scaler_filter: None,
                last_effective_fph: 0.0,
                last_fps_divisor: 0.0,
                last_override_active: false,
            }
        }
    }

    unsafe fn alloc_rgba16f_target(gl: &glow::Context, spec: Rgba16fTargetSpec) {
        gl.bind_texture(glow::TEXTURE_2D, Some(spec.tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA16F as i32,
            spec.size.width as i32,
            spec.size.height as i32,
            0,
            glow::RGBA,
            glow::FLOAT,
            None,
        );
        configure_tex_2d_sampling(gl, spec.filter);
        bind_fbo_color_texture(gl, spec.fbo, spec.tex);
    }

    unsafe fn setup_beam_output_buffer(&mut self, gl: &glow::Context, size: TexDims) {
        let clamped = size.clamped();
        if self.last_beam_output_size == clamped {
            return;
        }
        Self::alloc_rgba16f_target(
            gl,
            Rgba16fTargetSpec {
                tex: self.beam_texture,
                fbo: self.beam_fbo,
                size: clamped,
                filter: glow::LINEAR,
            },
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        self.last_beam_output_size = clamped;
    }

    unsafe fn copy_texture_to_fbo(
        &self,
        gl: &glow::Context,
        input_texture: glow::Texture,
        fbo_idx: usize,
        size: TexDims,
    ) {
        gl.disable(glow::SCISSOR_TEST);
        gl.use_program(Some(self.progs.copy));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_texture));
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.cycle_fbos[fbo_idx]));
        gl.viewport(0, 0, size.width as i32, size.height as i32);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn setup_cycle_buffers(
        &mut self,
        gl: &glow::Context,
        input_size: TexDims,
        scaler_filter: u8,
    ) {
        let clamped = input_size.clamped();
        let filter = scaler_gl_filter(scaler_filter);
        for (&tex, &fbo) in self.cycle_textures.iter().zip(self.cycle_fbos.iter()) {
            Self::alloc_rgba16f_target(
                gl,
                Rgba16fTargetSpec {
                    tex,
                    fbo,
                    size: clamped,
                    filter,
                },
            );
        }
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    }

    unsafe fn update_filter_mode(&self, gl: &glow::Context, scaler_filter: u8) {
        let filter_param = scaler_gl_filter(scaler_filter) as i32;
        for &texture in &self.cycle_textures {
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, filter_param);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, filter_param);
        }
        gl.bind_texture(glow::TEXTURE_2D, None);
    }

    unsafe fn prepare_steady_state_input(
        &self,
        gl: &glow::Context,
        input_texture: glow::Texture,
        scaler_filter: u8,
    ) -> BeamPassInput {
        // One-shot steady-state 1x capture (screenshots): sample `input_texture` directly
        // without touching the sub-frame history ring buffer or phase counters.
        gl.bind_vertex_array(Some(self.vertex_array));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_texture));
        configure_tex_2d_sampling(gl, scaler_gl_filter(scaler_filter));
        BeamPassInput {
            curr_tex: input_texture,
            prev1_tex: input_texture,
            prev2_tex: input_texture,
            i_frame: 0,
            frames_per_hz: 1.0,
            fps_divisor: 1.0,
            lcd_anti_retention: 0,
            scan_direction: 0,
        }
    }

    unsafe fn sync_cycle_buffers(
        &mut self,
        gl: &glow::Context,
        in_res: TexDims,
        scaler_filter: u8,
    ) {
        if self.last_input_size != in_res {
            self.setup_cycle_buffers(gl, in_res, scaler_filter);
            self.last_input_size = in_res;
            self.last_scaler_filter = Some(scaler_filter);
            self.history_initialized = false;
            self.last_crt_hz_counter = None;
        } else if self.last_scaler_filter != Some(scaler_filter) {
            self.update_filter_mode(gl, scaler_filter);
            self.last_scaler_filter = Some(scaler_filter);
        }
    }

    fn resolve_rolling_i_frame(&mut self, cfg: RollingTimingConfig) -> i32 {
        let override_active = cfg.override_frame.is_some();
        let timing_changed = (cfg.effective_fph - self.last_effective_fph).abs() > 1e-6
            || (cfg.fps_divisor - self.last_fps_divisor).abs() > 1e-6
            || override_active != self.last_override_active;
        if timing_changed {
            self.frame_counter = 0;
            self.curr_cycle_started = false;
            self.last_crt_hz_counter = None;
            self.last_effective_fph = cfg.effective_fph;
            self.last_fps_divisor = cfg.fps_divisor;
            self.last_override_active = override_active;
        }

        // Keep iFrame well within 24-bit float mantissa integer precision (16,777,216).
        if let Some(override_frame) = cfg.override_frame {
            return override_frame.rem_euclid(8_000_000);
        }
        if self.frame_counter >= 8_000_000 {
            self.frame_counter = 0;
            self.curr_cycle_started = false;
            self.last_crt_hz_counter = None;
        }
        self.frame_counter
    }

    unsafe fn latch_history_ring(&mut self, gl: &glow::Context, ctx: HistoryLatchCtx) {
        if !self.history_initialized {
            for i in 0..3 {
                self.copy_texture_to_fbo(gl, ctx.input_texture, i, ctx.in_res);
            }
            self.head_idx = 0;
            self.curr_cycle_started = ctx.wraps_this_subframe;
            self.last_crt_hz_counter = Some(ctx.crt_hz_counter);
            self.history_initialized = true;
            return;
        }
        if self.last_crt_hz_counter != Some(ctx.crt_hz_counter) {
            self.advance_cycle_slot(gl, ctx);
        } else if !self.curr_cycle_started && ctx.wraps_this_subframe {
            self.copy_texture_to_fbo(gl, ctx.input_texture, self.head_idx, ctx.in_res);
            self.curr_cycle_started = true;
        }
    }

    unsafe fn advance_cycle_slot(&mut self, gl: &glow::Context, ctx: HistoryLatchCtx) {
        self.head_idx = (self.head_idx + 1) % 3;
        let prev1_idx = (self.head_idx + 2) % 3;
        if !self.curr_cycle_started {
            self.copy_texture_to_fbo(gl, ctx.input_texture, prev1_idx, ctx.in_res);
        }
        if ctx.wraps_this_subframe {
            self.copy_texture_to_fbo(gl, ctx.input_texture, self.head_idx, ctx.in_res);
        }
        self.curr_cycle_started = ctx.wraps_this_subframe;
        self.last_crt_hz_counter = Some(ctx.crt_hz_counter);
    }

    fn active_cycle_textures(&self) -> (glow::Texture, glow::Texture, glow::Texture) {
        let prev1_tex = self.cycle_textures[(self.head_idx + 2) % 3];
        let prev2_tex = self.cycle_textures[(self.head_idx + 1) % 3];
        let curr_tex = if self.curr_cycle_started {
            self.cycle_textures[self.head_idx]
        } else {
            prev1_tex
        };
        (curr_tex, prev1_tex, prev2_tex)
    }

    fn build_beam_pass_input(
        &self,
        timing: CrtRasterTiming,
        params: &BeamShaderParams,
    ) -> BeamPassInput {
        let (curr_tex, prev1_tex, prev2_tex) = self.active_cycle_textures();
        BeamPassInput {
            curr_tex,
            prev1_tex,
            prev2_tex,
            i_frame: timing.i_frame,
            frames_per_hz: params.frames_per_hz.max(1.0),
            fps_divisor: timing.fps_divisor,
            lcd_anti_retention: i32::from(params.lcd_anti_retention),
            scan_direction: params.scan_direction.min(4) as i32,
        }
    }

    unsafe fn prepare_rolling_input(
        &mut self,
        gl: &glow::Context,
        input_texture: glow::Texture,
        in_res: TexDims,
        params: &BeamShaderParams,
    ) -> BeamPassInput {
        self.sync_cycle_buffers(gl, in_res, params.scaler_filter);
        let effective_fph = params.effective_frames_per_hz();
        let fps_divisor = params.fps_divisor.clamp(0.05, 1.0);
        let i_frame = self.resolve_rolling_i_frame(RollingTimingConfig {
            effective_fph,
            fps_divisor,
            override_frame: params.i_frame_override,
        });
        let timing = CrtRasterTiming {
            i_frame,
            fps_divisor,
            effective_frames_per_hz: effective_fph,
        };
        let latch = HistoryLatchCtx {
            input_texture,
            in_res,
            crt_hz_counter: compute_crt_hz_counter(timing),
            wraps_this_subframe: compute_crt_raster_pos(timing) * effective_fph + 1.0
                > effective_fph + 1e-5,
        };
        gl.bind_vertex_array(Some(self.vertex_array));
        self.latch_history_ring(gl, latch);
        self.build_beam_pass_input(timing, params)
    }

    unsafe fn upload_stage1_geometry_uniforms(
        &self,
        gl: &glow::Context,
        ctx: &Stage1DrawCtx,
        params: &BeamShaderParams,
    ) {
        let u = &self.stage1_u;
        gl.uniform_2_f32(
            u.output_res.as_ref(),
            ctx.tube_res.width as f32,
            ctx.tube_res.height as f32,
        );
        gl.uniform_2_f32(
            u.source_size.as_ref(),
            ctx.in_res.width as f32,
            ctx.in_res.height as f32,
        );
        gl.uniform_3_f32(
            u.background_color.as_ref(),
            params.background_color[0],
            params.background_color[1],
            params.background_color[2],
        );
        gl.uniform_1_f32(u.horizontal_stretch.as_ref(), params.horizontal_stretch);
        gl.uniform_1_f32(u.vibrance.as_ref(), params.vibrance);
        gl.uniform_1_i32(u.scaler_filter.as_ref(), params.scaler_filter as i32);
        gl.uniform_4_f32(
            u.border_crop.as_ref(),
            params.border_crop[0],
            params.border_crop[1],
            params.border_crop[2],
            params.border_crop[3],
        );
    }

    unsafe fn upload_stage1_scan_uniforms(
        &self,
        gl: &glow::Context,
        input: &BeamPassInput,
        params: &BeamShaderParams,
    ) {
        let u = &self.stage1_u;
        gl.uniform_1_i32(u.iframe.as_ref(), input.i_frame);
        gl.uniform_1_f32(u.frames_per_hz.as_ref(), input.frames_per_hz);
        gl.uniform_1_f32(u.gamma.as_ref(), params.gamma.clamp(1.0, 5.0));
        gl.uniform_1_f32(
            u.gain_vs_blur.as_ref(),
            params.gain_vs_blur.clamp(0.01, 1.0),
        );
        gl.uniform_1_f32(u.fps_divisor.as_ref(), input.fps_divisor);
        gl.uniform_1_i32(u.lcd_anti_retention.as_ref(), input.lcd_anti_retention);
        gl.uniform_1_f32(
            u.lcd_slew.as_ref(),
            params.lcd_inversion_compensation_slew.clamp(0.0, 0.05),
        );
        gl.uniform_1_i32(u.scan_direction.as_ref(), input.scan_direction);
        self.upload_stage1_splitscreen_uniforms(gl, params);
    }

    unsafe fn upload_stage1_splitscreen_uniforms(
        &self,
        gl: &glow::Context,
        params: &BeamShaderParams,
    ) {
        let u = &self.stage1_u;
        gl.uniform_1_i32(u.splitscreen.as_ref(), i32::from(params.splitscreen));
        gl.uniform_1_f32(
            u.splitscreen_x.as_ref(),
            params.splitscreen_x.clamp(0.0, 1.0),
        );
        gl.uniform_1_f32(
            u.splitscreen_y.as_ref(),
            params.splitscreen_y.clamp(0.0, 1.0),
        );
        gl.uniform_1_i32(
            u.splitscreen_border_px.as_ref(),
            params.splitscreen_border_px as i32,
        );
        gl.uniform_1_i32(
            u.splitscreen_match_brightness.as_ref(),
            i32::from(params.splitscreen_match_brightness),
        );
        gl.uniform_1_f32(u.h_sharp.as_ref(), params.h_sharp.clamp(1.0, 10.0));
        gl.uniform_1_f32(u.brightboost.as_ref(), params.brightboost.clamp(0.5, 2.5));
    }

    unsafe fn render_stage1_beam(
        &self,
        gl: &glow::Context,
        ctx: &Stage1DrawCtx,
        params: &BeamShaderParams,
    ) {
        gl.disable(glow::SCISSOR_TEST);
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.beam_fbo));
        gl.viewport(0, 0, ctx.tube_res.width as i32, ctx.tube_res.height as i32);

        gl.use_program(Some(self.progs.beam));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(ctx.input.curr_tex));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(ctx.input.prev1_tex));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, Some(ctx.input.prev2_tex));

        self.upload_stage1_geometry_uniforms(gl, ctx, params);
        self.upload_stage1_scan_uniforms(gl, &ctx.input, params);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, None);
    }

    unsafe fn upload_stage2_geometry_uniforms(
        &self,
        gl: &glow::Context,
        ctx: &Stage2DrawCtx,
        params: &BeamShaderParams,
    ) {
        let u = &self.stage2_u;
        gl.uniform_2_f32(
            u.output_res.as_ref(),
            ctx.out_res.width as f32,
            ctx.out_res.height as f32,
        );
        gl.uniform_2_f32(
            u.source_size.as_ref(),
            ctx.in_res.width as f32,
            ctx.in_res.height as f32,
        );
        gl.uniform_3_f32(
            u.background_color.as_ref(),
            params.background_color[0],
            params.background_color[1],
            params.background_color[2],
        );
        gl.uniform_1_f32(u.horizontal_stretch.as_ref(), params.horizontal_stretch);
        gl.uniform_4_f32(
            u.border_crop.as_ref(),
            params.border_crop[0],
            params.border_crop[1],
            params.border_crop[2],
            params.border_crop[3],
        );
        self.upload_stage2_curvature_uniforms(gl, params);
    }

    unsafe fn upload_stage2_curvature_uniforms(
        &self,
        gl: &glow::Context,
        params: &BeamShaderParams,
    ) {
        let u = &self.stage2_u;
        gl.uniform_1_f32(u.gamma.as_ref(), params.gamma.clamp(1.0, 5.0));
        gl.uniform_1_f32(u.post_gain.as_ref(), compute_mask_post_gain(params));
        gl.uniform_1_i32(u.curvature.as_ref(), i32::from(params.curvature));
        gl.uniform_1_f32(u.warp_x.as_ref(), params.warp_x.clamp(0.0, 0.25));
        gl.uniform_1_f32(u.warp_y.as_ref(), params.warp_y.clamp(0.0, 0.25));
        gl.uniform_1_f32(u.corner_size.as_ref(), params.corner_size.clamp(0.0, 0.10));
        gl.uniform_1_f32(
            u.screen_scale.as_ref(),
            params.screen_scale.clamp(50.0, 100.0),
        );
    }

    unsafe fn upload_stage2_mask_uniforms(&self, gl: &glow::Context, params: &BeamShaderParams) {
        let u = &self.stage2_u;
        gl.uniform_1_f32(
            u.scanline_strength.as_ref(),
            params.scanline_strength.clamp(0.0, 1.0),
        );
        gl.uniform_1_f32(u.beam_min.as_ref(), params.beam_min.clamp(0.3, 3.0));
        gl.uniform_1_f32(u.beam_max.as_ref(), params.beam_max.clamp(0.2, 3.0));
        gl.uniform_1_f32(
            u.shadow_mask.as_ref(),
            params.shadow_mask.clamp(0.0, 6.0).round(),
        );
        gl.uniform_1_f32(
            u.mask_strength.as_ref(),
            params.mask_strength.clamp(0.0, 1.0),
        );
        gl.uniform_1_f32(
            u.mask_size.as_ref(),
            params.mask_size.clamp(1.0, 4.0).round(),
        );
        gl.uniform_1_f32(u.mask_cutoff.as_ref(), params.mask_cutoff.clamp(0.0, 1.0));
        gl.uniform_1_f32(u.slot_mask.as_ref(), params.slot_mask.clamp(0.0, 1.0));
        gl.uniform_1_f32(
            u.double_slot.as_ref(),
            params.double_slot.clamp(1.0, 4.0).round(),
        );
        gl.uniform_1_f32(u.smooth_mask.as_ref(), params.smooth_mask.clamp(0.0, 1.5));
        gl.uniform_1_f32(u.halation.as_ref(), params.halation.clamp(0.0, 1.0));
    }

    unsafe fn render_stage2_mask(
        &self,
        gl: &glow::Context,
        ctx: &Stage2DrawCtx,
        params: &BeamShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, ctx.target_fbo);
        gl.viewport(0, 0, ctx.out_res.width as i32, ctx.out_res.height as i32);
        if ctx.scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }

        gl.use_program(Some(self.progs.mask));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.beam_texture));
        self.upload_stage2_geometry_uniforms(gl, ctx, params);
        self.upload_stage2_mask_uniforms(gl, params);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
    }

    pub unsafe fn paint(
        &mut self,
        gl: &glow::Context,
        target: BeamPaintTarget,
        params: &BeamShaderParams,
    ) {
        let in_res = target.input_res.clamped();
        let out_res = TexDims {
            width: (target.output_size.0 as u32).max(1),
            height: (target.output_size.1 as u32).max(1),
        };
        let tube_res = compute_beam_tube_size(in_res, out_res, params);
        self.setup_beam_output_buffer(gl, tube_res);

        let input = if params.steady_state_one_shot {
            self.prepare_steady_state_input(gl, target.input_texture, params.scaler_filter)
        } else {
            self.prepare_rolling_input(gl, target.input_texture, in_res, params)
        };
        let stage1 = Stage1DrawCtx {
            input,
            in_res,
            tube_res,
        };
        let stage2 = Stage2DrawCtx {
            in_res,
            out_res,
            scissor_enabled: target.scissor_enabled,
            target_fbo: target.target_fbo,
        };
        self.render_stage1_beam(gl, &stage1, params);
        self.render_stage2_mask(gl, &stage2, params);

        if !params.steady_state_one_shot && params.i_frame_override.is_none() {
            self.frame_counter = self.frame_counter.wrapping_add(1);
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            self.progs.destroy(gl);
            gl.delete_vertex_array(self.vertex_array);
            gl.delete_buffer(self.vbo);
            for fbo in self.cycle_fbos {
                gl.delete_framebuffer(fbo);
            }
            for texture in self.cycle_textures {
                gl.delete_texture(texture);
            }
            gl.delete_framebuffer(self.beam_fbo);
            gl.delete_texture(self.beam_texture);
        }
    }
}

/// Computes the integer `crtHzCounter` matching `fs_crt_beam.glsl`:
/// `effectiveFrame = floor(float(iFrame) * FPS_DIVISOR)`
/// `crtHzCounter = floor(effectiveFrame / effective_frames_per_hz)`
pub fn compute_crt_hz_counter(timing: CrtRasterTiming) -> i64 {
    let effective_frame = ((timing.i_frame as f32) * timing.fps_divisor).floor();
    let denom = timing.effective_frames_per_hz.max(1.0);
    (effective_frame / denom).floor() as i64
}

/// Computes `crtRasterPos` in `[0.0, 1.0)` matching `fs_crt_beam.glsl`:
/// `crtRasterPos = mod(effectiveFrame, effective_frames_per_hz) / effective_frames_per_hz`
pub fn compute_crt_raster_pos(timing: CrtRasterTiming) -> f32 {
    let effective_frame = ((timing.i_frame as f32) * timing.fps_divisor).floor();
    let denom = timing.effective_frames_per_hz.max(1.0);
    let rem = effective_frame - (effective_frame / denom).floor() * denom;
    rem / denom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_overlap(min_a: f32, max_a: f32, min_b: f32, max_b: f32) -> f32 {
        (max_a.min(max_b) - min_a.max(min_b)).max(0.0)
    }

    #[test]
    fn test_crt_beam_cycle_counter_and_raster_pos_at_120hz() {
        let params = BeamShaderParams {
            lcd_anti_retention: false,
            frames_per_hz: 2.0, // 120Hz native / 60Hz CRT
            ..BeamShaderParams::default()
        };
        let eff_fph = params.effective_frames_per_hz();
        assert_eq!(eff_fph, 2.0);

        let timing = |i_frame| CrtRasterTiming {
            i_frame,
            fps_divisor: 1.0,
            effective_frames_per_hz: eff_fph,
        };

        // Frame 0: cycle 0, top half (raster pos 0.0)
        assert_eq!(compute_crt_hz_counter(timing(0)), 0);
        assert!((compute_crt_raster_pos(timing(0)) - 0.0).abs() < 1e-6);

        // Frame 1: cycle 0, bottom half (raster pos 0.5)
        assert_eq!(compute_crt_hz_counter(timing(1)), 0);
        assert!((compute_crt_raster_pos(timing(1)) - 0.5).abs() < 1e-6);

        // Frame 2: cycle 1, top half (raster pos 0.0)
        assert_eq!(compute_crt_hz_counter(timing(2)), 1);
        assert!((compute_crt_raster_pos(timing(2)) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn test_lcd_anti_retention_adds_slew_only_for_even_integers() {
        let mut params = BeamShaderParams {
            lcd_anti_retention: true,
            lcd_inversion_compensation_slew: 0.001,
            ..BeamShaderParams::default()
        };

        params.frames_per_hz = 2.0; // Even integer (120Hz)
        assert!((params.effective_frames_per_hz() - 2.001).abs() < 1e-6);

        params.frames_per_hz = 4.0; // Even integer (240Hz)
        assert!((params.effective_frames_per_hz() - 4.001).abs() < 1e-6);

        params.frames_per_hz = 3.0; // Odd integer (180Hz) -> no slew needed
        assert!((params.effective_frames_per_hz() - 3.0).abs() < 1e-6);

        params.frames_per_hz = 2.5; // Non-integer -> no extra slew needed
        assert!((params.effective_frames_per_hz() - 2.5).abs() < 1e-6);
    }

    #[test]
    fn test_beam_overlap_integral_across_full_refresh_cycle() {
        // Verify that for any scanline position pos in [0, 1] and any channel value c in [0, 1],
        // integrating getPixelTubeColor's normalized overlap weights across a full integer
        // FRAMES_PER_HZ cycle reconstructs c identically across every scanline position.
        let frames_per_hz = 4; // 240Hz / 60Hz = 4 subframes per cycle
        let fph = frames_per_hz as f32;
        let c = 0.65f32;
        let gain_vs_blur = 0.7f32;

        for y_step in 0..=20 {
            let pos = y_step as f32 / 20.0;
            let mut accum_signal = 0.0f32;

            for f in 0..frames_per_hz {
                let crt_raster_pos = f as f32 / fph;
                let w_prev2 = get_overlap(
                    pos - 2.0,
                    pos - 2.0 + c * gain_vs_blur,
                    crt_raster_pos,
                    crt_raster_pos + 1.0 / fph,
                );
                let w_prev1 = get_overlap(
                    pos - 1.0,
                    pos - 1.0 + c * gain_vs_blur,
                    crt_raster_pos,
                    crt_raster_pos + 1.0 / fph,
                );
                let w_curr = get_overlap(
                    pos,
                    pos + c * gain_vs_blur,
                    crt_raster_pos,
                    crt_raster_pos + 1.0 / fph,
                );
                let sub_signal = (w_prev2 + w_prev1 + w_curr) * fph / gain_vs_blur;
                accum_signal += sub_signal / fph;
            }

            assert!(
                (accum_signal - c).abs() < 1e-5,
                "Overlap integral mismatch at pos={}: got {}, expected {}",
                pos,
                accum_signal,
                c
            );
        }
    }

    #[test]
    fn test_beam_shader_contains_all_renderer_uniforms() {
        assert!(
            FS_BLIT.contains("uniform sampler2D u_texture;"),
            "FS_BLIT must declare `u_texture`"
        );
        let required_uniforms = [
            "uniform sampler2D frame_curr;",
            "uniform sampler2D frame_prev1;",
            "uniform sampler2D frame_prev2;",
            "uniform vec2 outputResolution;",
            "uniform vec2 source_size;",
            "uniform vec3 background_color;",
            "uniform float horizontal_stretch;",
            "uniform float vibrance;",
            "uniform int scaler_filter;",
            "uniform vec4 border_crop;",
            "uniform int iFrame;",
            "uniform float frames_per_hz;",
            "uniform float gamma;",
            "uniform float gain_vs_blur;",
            "uniform float fps_divisor;",
            "uniform int lcd_anti_retention;",
            "uniform float lcd_inversion_compensation_slew;",
            "uniform int scan_direction;",
            "uniform int splitscreen;",
            "uniform float splitscreen_x;",
            "uniform float splitscreen_y;",
            "uniform int splitscreen_border_px;",
            "uniform int splitscreen_match_brightness;",
            "uniform float h_sharp;",
            "uniform float brightboost;",
        ];
        for decl in required_uniforms {
            assert!(
                FS_CRT_BEAM.contains(decl),
                "FS_CRT_BEAM is missing exact uniform declaration `{decl}`"
            );
        }

        let required_mask_uniforms = [
            "uniform sampler2D beam_texture;",
            "uniform vec2 outputResolution;",
            "uniform vec2 source_size;",
            "uniform vec3 background_color;",
            "uniform float horizontal_stretch;",
            "uniform vec4 border_crop;",
            "uniform float gamma;",
            "uniform float post_gain;",
            "uniform int curvature;",
            "uniform float warp_x;",
            "uniform float warp_y;",
            "uniform float corner_size;",
            "uniform float screen_scale;",
            "uniform float scanline_strength;",
            "uniform float beam_min;",
            "uniform float beam_max;",
            "uniform float shadow_mask;",
            "uniform float mask_strength;",
            "uniform float mask_size;",
            "uniform float mask_cutoff;",
            "uniform float slot_mask;",
            "uniform float double_slot;",
            "uniform float smooth_mask;",
            "uniform float halation;",
        ];
        for decl in required_mask_uniforms {
            assert!(
                FS_CRT_BEAM_MASK.contains(decl),
                "FS_CRT_BEAM_MASK is missing exact uniform declaration `{decl}`"
            );
        }
    }

    #[test]
    fn test_post_beam_mask_preserves_talbot_plateau_and_gamma_curve() {
        // Verify that applying Stage 2 (scanline profile + phosphor mask) in linear light
        // parameterized by steady-state cycle luminance `steady_luma` preserves:
        // 1. Talbot-Plateau vertical phase invariance (zero stationary horizontal banding across pos in [0, 1]).
        // 2. Macroscopic gamma curve across IRE levels (mean transmittance across a scanline + mask triad is 1.0).
        let frames_per_hz = 3; // 180Hz / 60Hz = 3 subframes per cycle
        let fph = frames_per_hz as f32;
        let gain_vs_blur = 0.65f32;
        let brightboost = 1.15f32;
        let eff_gain = (gain_vs_blur * brightboost).clamp(0.01, 1.0);
        let scanline_strength = 0.55f32;
        let beam_min = 1.35f32;
        let beam_max = 1.05f32;

        // Mean-normalized raised-cosine scanline profile matching `fs_crt_beam_mask.glsl`
        let eval_scanline_gain = |f_line: f32, steady_luma: f32| -> f32 {
            let luma = steady_luma.clamp(0.0, 1.0);
            let p = (beam_min + (beam_max - beam_min) * luma).clamp(0.30, 3.0);
            let cos_wave = 0.5 + 0.5 * (2.0 * std::f32::consts::PI * f_line).cos();
            let raw_profile = cos_wave.powf(p);
            let mean_profile = 1.0 / (1.0 + 3.0 * p + (0.14159265 * p * p) / (1.0 + p)).sqrt();
            let norm_profile = 1.0 + (raw_profile / mean_profile.max(0.25) - 1.0) * 0.65;
            1.0 + (norm_profile - 1.0) * scanline_strength
        };

        // Check across multiple IRE levels
        for ire_step in 1..=10 {
            let c_linear = (ire_step as f32 / 10.0).powf(2.4);
            let steady_luma = c_linear;

            // 1. Verify Talbot-Plateau phase invariance at a fixed sub-scanline position f_line = 0.25:
            // Changing macro vertical position `pos` changes how energy is split across subframes,
            // e.g. (1.0, 0.4, 0.0) vs (0.7, 0.7, 0.0), but the time-integrated linear light after Stage 2
            // must be identical for every `pos` in [0, 1] (zero horizontal phase banding).
            let f_line_test = 0.25f32;
            let scan_gain = eval_scanline_gain(f_line_test, steady_luma);
            let mut ref_integrated: Option<f32> = None;

            for y_step in 0..=20 {
                let pos = y_step as f32 / 20.0;
                let mut accum_linear = 0.0f32;
                for f in 0..frames_per_hz {
                    let crt_raster_pos = f as f32 / fph;
                    let w_prev2 = get_overlap(
                        pos - 2.0,
                        pos - 2.0 + c_linear * eff_gain,
                        crt_raster_pos,
                        crt_raster_pos + 1.0 / fph,
                    );
                    let w_prev1 = get_overlap(
                        pos - 1.0,
                        pos - 1.0 + c_linear * eff_gain,
                        crt_raster_pos,
                        crt_raster_pos + 1.0 / fph,
                    );
                    let w_curr = get_overlap(
                        pos,
                        pos + c_linear * eff_gain,
                        crt_raster_pos,
                        crt_raster_pos + 1.0 / fph,
                    );
                    // Stage 1 linear output
                    let stage1_linear = (w_prev2 + w_prev1 + w_curr) * fph;
                    // Stage 2 linear spatial filter
                    let stage2_linear = stage1_linear * scan_gain;
                    accum_linear += stage2_linear / fph;
                }
                if let Some(expected) = ref_integrated {
                    assert!(
                        (accum_linear - expected).abs() < 1e-5,
                        "Talbot-Plateau banding detected at pos={pos}: got {accum_linear}, expected {expected}"
                    );
                } else {
                    ref_integrated = Some(accum_linear);
                }
            }

            // 2. Verify gamma-curve preservation: spatial average across a scanline period f_line in [0, 1]
            // preserves the macroscopic linear luminance ratio `c_linear * eff_gain` within ~3%.
            let n_samples = 64;
            let mut line_avg_gain = 0.0f32;
            for i in 0..n_samples {
                let f_line = (i as f32 + 0.5) / n_samples as f32;
                line_avg_gain += eval_scanline_gain(f_line, steady_luma) / n_samples as f32;
            }
            assert!(
                (line_avg_gain - 1.0).abs() < 0.035,
                "Scanline profile distorted macroscopic gamma curve at c_linear={c_linear}: mean gain={line_avg_gain}"
            );
        }
    }
}
