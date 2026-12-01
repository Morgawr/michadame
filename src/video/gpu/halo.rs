use super::geometry::TexDims;
use super::params::HaloShaderParams;
use super::programs::{
    bind_fbo_color_texture, compile_program, configure_tex_2d_sampling, create_fullscreen_quad,
    ShaderSourcePair, FS_HALO_BLOOM_H, FS_HALO_BLOOM_V, FS_HALO_COMPOSITE, FS_HALO_FINAL,
    FS_HALO_GLOW_H, FS_HALO_GLOW_V, FS_HALO_LINEARIZE, VS_SRC,
};
use eframe::glow::{self, HasContext};

const BORDER_H_SRC: &str = include_str!("../shaders/fs_halo_border_h.glsl");

/// Per-frame target and surface geometry passed to `HaloRenderer::paint`.
#[derive(Clone, Copy, Debug)]
pub struct HaloPaintTarget {
    pub input_texture: glow::Texture,
    pub input_res: TexDims,
    pub output_size: (f32, f32),
    pub scissor_enabled: bool,
    pub target_fbo: Option<glow::Framebuffer>,
    pub allow_bilinear_preupscale: bool,
}

struct HaloPrograms {
    linearize: glow::Program,
    glow_h: glow::Program,
    glow_v: glow::Program,
    bloom_h: glow::Program,
    bloom_v: glow::Program,
    composite: glow::Program,
    border_h: glow::Program,
    final_prog: glow::Program,
}

impl HaloPrograms {
    unsafe fn compile_frag(gl: &glow::Context, fragment: &'static str) -> glow::Program {
        compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment,
            },
        )
    }

    unsafe fn bind_single_sampler(gl: &glow::Context, prog: glow::Program, name: &str) {
        gl.use_program(Some(prog));
        gl.uniform_1_i32(gl.get_uniform_location(prog, name).as_ref(), 0);
    }

    unsafe fn compile(gl: &glow::Context) -> Self {
        let progs = Self {
            linearize: Self::compile_frag(gl, FS_HALO_LINEARIZE),
            glow_h: Self::compile_frag(gl, FS_HALO_GLOW_H),
            glow_v: Self::compile_frag(gl, FS_HALO_GLOW_V),
            bloom_h: Self::compile_frag(gl, FS_HALO_BLOOM_H),
            bloom_v: Self::compile_frag(gl, FS_HALO_BLOOM_V),
            composite: Self::compile_frag(gl, FS_HALO_COMPOSITE),
            border_h: Self::compile_frag(gl, BORDER_H_SRC),
            final_prog: Self::compile_frag(gl, FS_HALO_FINAL),
        };
        progs.bind_samplers(gl);
        progs
    }

    unsafe fn bind_samplers(&self, gl: &glow::Context) {
        for prog in [
            self.linearize,
            self.glow_h,
            self.glow_v,
            self.bloom_h,
            self.bloom_v,
        ] {
            Self::bind_single_sampler(gl, prog, "video_texture");
        }
        Self::bind_single_sampler(gl, self.border_h, "DeconvPass");

        gl.use_program(Some(self.composite));
        for (name, unit) in [("LinearizePass", 0), ("GlowPass", 1), ("BloomPass", 2)] {
            gl.uniform_1_i32(gl.get_uniform_location(self.composite, name).as_ref(), unit);
        }
        gl.use_program(Some(self.final_prog));
        for (name, unit) in [("DeconvPass", 0), ("BorderHPass", 1)] {
            gl.uniform_1_i32(
                gl.get_uniform_location(self.final_prog, name).as_ref(),
                unit,
            );
        }
        gl.use_program(None);
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        for prog in [
            self.linearize,
            self.glow_h,
            self.glow_v,
            self.bloom_h,
            self.bloom_v,
            self.composite,
            self.border_h,
            self.final_prog,
        ] {
            gl.delete_program(prog);
        }
    }
}

struct HaloCompositeUniforms {
    output_res: Option<glow::UniformLocation>,
    source_size: Option<glow::UniformLocation>,
    horizontal_stretch: Option<glow::UniformLocation>,
    halo_zoom: Option<glow::UniformLocation>,
    beam_min: Option<glow::UniformLocation>,
    beam_max: Option<glow::UniformLocation>,
    beam_size: Option<glow::UniformLocation>,
    h_sharp: Option<glow::UniformLocation>,
    corner_size: Option<glow::UniformLocation>,
    border_crop: Option<glow::UniformLocation>,
    brightboost: Option<glow::UniformLocation>,
    brightboost1: Option<glow::UniformLocation>,
    glow: Option<glow::UniformLocation>,
    bloom: Option<glow::UniformLocation>,
    halation: Option<glow::UniformLocation>,
    shadow_mask: Option<glow::UniformLocation>,
    masksize: Option<glow::UniformLocation>,
    maskstr: Option<glow::UniformLocation>,
    mcut: Option<glow::UniformLocation>,
    slotmask: Option<glow::UniformLocation>,
    slotmask1: Option<glow::UniformLocation>,
    double_slot: Option<glow::UniformLocation>,
    smoothmask: Option<glow::UniformLocation>,
    curvature: Option<glow::UniformLocation>,
    vibrance: Option<glow::UniformLocation>,
}

impl HaloCompositeUniforms {
    unsafe fn from_program(gl: &glow::Context, prog: glow::Program) -> Self {
        let loc = |name| gl.get_uniform_location(prog, name);
        Self {
            output_res: loc("outputResolution"),
            source_size: loc("SourceSize"),
            horizontal_stretch: loc("horizontal_stretch"),
            halo_zoom: loc("halo_zoom"),
            beam_min: loc("beam_min"),
            beam_max: loc("beam_max"),
            beam_size: loc("beam_size"),
            h_sharp: loc("h_sharp"),
            corner_size: loc("corner_size"),
            border_crop: loc("border_crop"),
            brightboost: loc("brightboost"),
            brightboost1: loc("brightboost1"),
            glow: loc("glow"),
            bloom: loc("bloom"),
            halation: loc("halation"),
            shadow_mask: loc("shadow_mask"),
            masksize: loc("masksize"),
            maskstr: loc("maskstr"),
            mcut: loc("mcut"),
            slotmask: loc("slotmask"),
            slotmask1: loc("slotmask1"),
            double_slot: loc("double_slot"),
            smoothmask: loc("smoothmask"),
            curvature: loc("curvature"),
            vibrance: loc("vibrance"),
        }
    }
}

struct HaloAuxUniforms {
    glow_h_source_size: Option<glow::UniformLocation>,
    glow_v_source_size: Option<glow::UniformLocation>,
    bloom_h_source_size: Option<glow::UniformLocation>,
    bloom_v_source_size: Option<glow::UniformLocation>,
    border_h_output_res: Option<glow::UniformLocation>,
    border_h_source_size: Option<glow::UniformLocation>,
    border_h_horizontal_stretch: Option<glow::UniformLocation>,
    final_output_res: Option<glow::UniformLocation>,
    final_source_size: Option<glow::UniformLocation>,
    final_horizontal_stretch: Option<glow::UniformLocation>,
    final_halo_zoom: Option<glow::UniformLocation>,
    final_halo_intensity: Option<glow::UniformLocation>,
    final_background_color: Option<glow::UniformLocation>,
    final_border_crop: Option<glow::UniformLocation>,
}

impl HaloAuxUniforms {
    unsafe fn from_programs(gl: &glow::Context, p: &HaloPrograms) -> Self {
        Self {
            glow_h_source_size: gl.get_uniform_location(p.glow_h, "SourceSize"),
            glow_v_source_size: gl.get_uniform_location(p.glow_v, "SourceSize"),
            bloom_h_source_size: gl.get_uniform_location(p.bloom_h, "SourceSize"),
            bloom_v_source_size: gl.get_uniform_location(p.bloom_v, "SourceSize"),
            border_h_output_res: gl.get_uniform_location(p.border_h, "outputResolution"),
            border_h_source_size: gl.get_uniform_location(p.border_h, "SourceSize"),
            border_h_horizontal_stretch: gl.get_uniform_location(p.border_h, "horizontal_stretch"),
            final_output_res: gl.get_uniform_location(p.final_prog, "outputResolution"),
            final_source_size: gl.get_uniform_location(p.final_prog, "SourceSize"),
            final_horizontal_stretch: gl.get_uniform_location(p.final_prog, "horizontal_stretch"),
            final_halo_zoom: gl.get_uniform_location(p.final_prog, "halo_zoom"),
            final_halo_intensity: gl.get_uniform_location(p.final_prog, "halo_intensity"),
            final_background_color: gl.get_uniform_location(p.final_prog, "background_color"),
            final_border_crop: gl.get_uniform_location(p.final_prog, "border_crop"),
        }
    }
}

#[derive(Clone, Copy)]
struct BlurPassStep {
    fbo: glow::Framebuffer,
    prog: glow::Program,
    input_tex: glow::Texture,
}

#[derive(Clone, Copy)]
struct HaloFinalCtx {
    in_size: TexDims,
    out_size: TexDims,
    scissor_enabled: bool,
    target_fbo: Option<glow::Framebuffer>,
}

pub struct HaloRenderer {
    progs: HaloPrograms,
    composite_u: HaloCompositeUniforms,
    aux_u: HaloAuxUniforms,

    fbos: [glow::Framebuffer; 7],
    textures: [glow::Texture; 7],
    vertex_array: glow::VertexArray,
    vbo: glow::Buffer,

    last_input_size: TexDims,
    last_output_size: TexDims,
    last_source_tex: Option<glow::Texture>,
    last_source_captured_at: Option<i64>,
    last_in_size: TexDims,
    last_raw_input_res: TexDims,
    last_allow_preupscale: bool,
    glow_valid: bool,
    bloom_valid: bool,
}

impl HaloRenderer {
    pub fn new(gl: &glow::Context) -> Self {
        unsafe {
            let progs = HaloPrograms::compile(gl);
            let composite_u = HaloCompositeUniforms::from_program(gl, progs.composite);
            let aux_u = HaloAuxUniforms::from_programs(gl, &progs);
            let (vertex_array, vbo) = create_fullscreen_quad(gl);

            Self {
                progs,
                composite_u,
                aux_u,
                fbos: std::array::from_fn(|_| gl.create_framebuffer().unwrap()),
                textures: std::array::from_fn(|_| gl.create_texture().unwrap()),
                vertex_array,
                vbo,
                last_input_size: TexDims::default(),
                last_output_size: TexDims::default(),
                last_source_tex: None,
                last_source_captured_at: None,
                last_in_size: TexDims::default(),
                last_raw_input_res: TexDims::default(),
                last_allow_preupscale: false,
                glow_valid: false,
                bloom_valid: false,
            }
        }
    }

    unsafe fn allocate_fbo_range(
        &self,
        gl: &glow::Context,
        range: std::ops::RangeInclusive<usize>,
        size: TexDims,
    ) {
        let clamped = size.clamped();
        for i in range {
            let texture = self.textures[i];
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA16F as i32,
                clamped.width as i32,
                clamped.height as i32,
                0,
                glow::RGBA,
                glow::FLOAT,
                None,
            );
            configure_tex_2d_sampling(gl, glow::LINEAR);
            bind_fbo_color_texture(gl, self.fbos[i], texture);
        }
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    }

    unsafe fn ensure_fbo_sizes(&mut self, gl: &glow::Context, in_size: TexDims, out_size: TexDims) {
        if self.last_input_size != in_size {
            self.allocate_fbo_range(gl, 0..=4, in_size);
            self.last_input_size = in_size;
            self.last_source_tex = None;
            self.last_source_captured_at = None;
            self.glow_valid = false;
            self.bloom_valid = false;
        }
        if self.last_output_size != out_size {
            self.allocate_fbo_range(gl, 5..=6, out_size);
            self.last_output_size = out_size;
        }
    }

    fn is_source_cache_hit(
        &self,
        target: &HaloPaintTarget,
        in_size: TexDims,
        params: &HaloShaderParams,
    ) -> bool {
        matches!(params.source_captured_at, Some(ts) if ts > 0)
            && self.last_source_tex == Some(target.input_texture)
            && self.last_source_captured_at == params.source_captured_at
            && self.last_in_size == in_size
            && self.last_raw_input_res == target.input_res
            && self.last_allow_preupscale == target.allow_bilinear_preupscale
    }

    unsafe fn draw_with_optional_linear_filter(gl: &glow::Context, force_linear: bool) {
        let saved_filters = force_linear.then(|| {
            let min_f = gl.get_tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER);
            let mag_f = gl.get_tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER);
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            (min_f, mag_f)
        });
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        if let Some((min_f, mag_f)) = saved_filters {
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, min_f);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, mag_f);
        }
    }

    unsafe fn run_linearize_pass(
        &mut self,
        gl: &glow::Context,
        target: &HaloPaintTarget,
        in_size: TexDims,
        params: &HaloShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbos[0]));
        gl.viewport(0, 0, in_size.width as i32, in_size.height as i32);
        gl.use_program(Some(self.progs.linearize));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(target.input_texture));

        let force_linear = target.allow_bilinear_preupscale && in_size != target.input_res;
        Self::draw_with_optional_linear_filter(gl, force_linear);

        self.last_source_tex = Some(target.input_texture);
        self.last_source_captured_at = params.source_captured_at;
        self.last_in_size = in_size;
        self.last_raw_input_res = target.input_res;
        self.last_allow_preupscale = target.allow_bilinear_preupscale;
        self.glow_valid = false;
        self.bloom_valid = false;
    }

    unsafe fn run_blur_step(
        gl: &glow::Context,
        step: BlurPassStep,
        source_size_loc: Option<&glow::UniformLocation>,
        in_size: TexDims,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(step.fbo));
        gl.viewport(0, 0, in_size.width as i32, in_size.height as i32);
        gl.use_program(Some(step.prog));
        gl.uniform_2_f32(source_size_loc, in_size.width as f32, in_size.height as f32);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(step.input_tex));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn run_glow_passes(&mut self, gl: &glow::Context, in_size: TexDims) {
        Self::run_blur_step(
            gl,
            BlurPassStep {
                fbo: self.fbos[1],
                prog: self.progs.glow_h,
                input_tex: self.textures[0],
            },
            self.aux_u.glow_h_source_size.as_ref(),
            in_size,
        );
        Self::run_blur_step(
            gl,
            BlurPassStep {
                fbo: self.fbos[2],
                prog: self.progs.glow_v,
                input_tex: self.textures[1],
            },
            self.aux_u.glow_v_source_size.as_ref(),
            in_size,
        );
        self.glow_valid = true;
    }

    unsafe fn run_bloom_passes(&mut self, gl: &glow::Context, in_size: TexDims) {
        Self::run_blur_step(
            gl,
            BlurPassStep {
                fbo: self.fbos[3],
                prog: self.progs.bloom_h,
                input_tex: self.textures[0],
            },
            self.aux_u.bloom_h_source_size.as_ref(),
            in_size,
        );
        Self::run_blur_step(
            gl,
            BlurPassStep {
                fbo: self.fbos[4],
                prog: self.progs.bloom_v,
                input_tex: self.textures[3],
            },
            self.aux_u.bloom_v_source_size.as_ref(),
            in_size,
        );
        self.bloom_valid = true;
    }

    unsafe fn upload_composite_geometry_uniforms(
        &self,
        gl: &glow::Context,
        in_size: TexDims,
        out_size: TexDims,
        params: &HaloShaderParams,
    ) {
        let u = &self.composite_u;
        gl.uniform_2_f32(
            u.output_res.as_ref(),
            out_size.width as f32,
            out_size.height as f32,
        );
        gl.uniform_2_f32(
            u.source_size.as_ref(),
            in_size.width as f32,
            in_size.height as f32,
        );
        gl.uniform_1_f32(u.horizontal_stretch.as_ref(), params.horizontal_stretch);
        gl.uniform_1_f32(u.halo_zoom.as_ref(), params.halo_zoom);
        gl.uniform_1_f32(u.beam_min.as_ref(), params.beam_min);
        gl.uniform_1_f32(u.beam_max.as_ref(), params.beam_max);
        gl.uniform_1_f32(u.beam_size.as_ref(), params.beam_size);
        gl.uniform_1_f32(u.h_sharp.as_ref(), params.h_sharp);
        gl.uniform_1_f32(u.corner_size.as_ref(), params.corner_size);
        gl.uniform_4_f32(
            u.border_crop.as_ref(),
            params.border_crop[0],
            params.border_crop[1],
            params.border_crop[2],
            params.border_crop[3],
        );
    }

    unsafe fn upload_composite_mask_uniforms(&self, gl: &glow::Context, params: &HaloShaderParams) {
        let u = &self.composite_u;
        gl.uniform_1_f32(u.brightboost.as_ref(), params.brightboost);
        gl.uniform_1_f32(u.brightboost1.as_ref(), params.brightboost1);
        gl.uniform_1_f32(u.glow.as_ref(), params.glow);
        gl.uniform_1_f32(u.bloom.as_ref(), params.bloom);
        gl.uniform_1_f32(u.halation.as_ref(), params.halation);
        gl.uniform_1_f32(u.shadow_mask.as_ref(), params.shadow_mask);
        gl.uniform_1_f32(u.masksize.as_ref(), params.masksize);
        gl.uniform_1_f32(u.maskstr.as_ref(), params.maskstr);
        gl.uniform_1_f32(u.mcut.as_ref(), params.mcut);
        gl.uniform_1_f32(u.slotmask.as_ref(), params.slotmask);
        gl.uniform_1_f32(u.slotmask1.as_ref(), params.slotmask1);
        gl.uniform_1_f32(u.double_slot.as_ref(), params.double_slot);
        gl.uniform_1_f32(u.smoothmask.as_ref(), params.smoothmask);
        gl.uniform_1_i32(u.curvature.as_ref(), i32::from(params.curvature));
        gl.uniform_1_f32(u.vibrance.as_ref(), params.vibrance);
    }

    unsafe fn run_composite_pass(
        &self,
        gl: &glow::Context,
        in_size: TexDims,
        out_size: TexDims,
        params: &HaloShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbos[6]));
        gl.viewport(0, 0, out_size.width as i32, out_size.height as i32);
        gl.use_program(Some(self.progs.composite));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[0]));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[2]));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[4]));
        self.upload_composite_geometry_uniforms(gl, in_size, out_size, params);
        self.upload_composite_mask_uniforms(gl, params);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn run_border_h_pass(
        &self,
        gl: &glow::Context,
        in_size: TexDims,
        out_size: TexDims,
        params: &HaloShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbos[5]));
        gl.viewport(0, 0, out_size.width as i32, out_size.height as i32);
        gl.use_program(Some(self.progs.border_h));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[6]));
        gl.uniform_2_f32(
            self.aux_u.border_h_output_res.as_ref(),
            out_size.width as f32,
            out_size.height as f32,
        );
        gl.uniform_2_f32(
            self.aux_u.border_h_source_size.as_ref(),
            in_size.width as f32,
            in_size.height as f32,
        );
        gl.uniform_1_f32(
            self.aux_u.border_h_horizontal_stretch.as_ref(),
            params.horizontal_stretch,
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn upload_final_uniforms(
        &self,
        gl: &glow::Context,
        ctx: &HaloFinalCtx,
        params: &HaloShaderParams,
    ) {
        let u = &self.aux_u;
        gl.uniform_2_f32(
            u.final_output_res.as_ref(),
            ctx.out_size.width as f32,
            ctx.out_size.height as f32,
        );
        gl.uniform_2_f32(
            u.final_source_size.as_ref(),
            ctx.in_size.width as f32,
            ctx.in_size.height as f32,
        );
        gl.uniform_1_f32(
            u.final_horizontal_stretch.as_ref(),
            params.horizontal_stretch,
        );
        gl.uniform_1_f32(u.final_halo_zoom.as_ref(), params.halo_zoom);
        gl.uniform_1_f32(u.final_halo_intensity.as_ref(), params.halo_intensity);
        gl.uniform_3_f32(
            u.final_background_color.as_ref(),
            params.background_color[0],
            params.background_color[1],
            params.background_color[2],
        );
        gl.uniform_4_f32(
            u.final_border_crop.as_ref(),
            params.border_crop[0],
            params.border_crop[1],
            params.border_crop[2],
            params.border_crop[3],
        );
    }

    unsafe fn run_final_pass(
        &self,
        gl: &glow::Context,
        ctx: &HaloFinalCtx,
        params: &HaloShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, ctx.target_fbo);
        gl.viewport(0, 0, ctx.out_size.width as i32, ctx.out_size.height as i32);
        gl.use_program(Some(self.progs.final_prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[6]));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[5]));
        self.upload_final_uniforms(gl, ctx, params);
        if ctx.scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn reset_gl_state(gl: &glow::Context) {
        for unit in [glow::TEXTURE2, glow::TEXTURE1, glow::TEXTURE0] {
            gl.active_texture(unit);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        gl.use_program(None);
    }

    unsafe fn run_pre_composite_passes(
        &mut self,
        gl: &glow::Context,
        target: &HaloPaintTarget,
        in_size: TexDims,
        params: &HaloShaderParams,
    ) {
        if !self.is_source_cache_hit(target, in_size, params) {
            self.run_linearize_pass(gl, target, in_size, params);
        }
        if params.glow.abs() > 0.01 && !self.glow_valid {
            self.run_glow_passes(gl, in_size);
        }
        if (params.bloom.abs() > 0.01 || params.halation.abs() > 0.01) && !self.bloom_valid {
            self.run_bloom_passes(gl, in_size);
        }
    }

    pub unsafe fn paint(
        &mut self,
        gl: &glow::Context,
        target: HaloPaintTarget,
        params: &HaloShaderParams,
    ) {
        let in_size = TexDims::from(halo_working_resolution(
            target.input_res.as_tuple(),
            target.allow_bilinear_preupscale,
        ));
        let out_size = TexDims {
            width: (target.output_size.0 as u32).max(1),
            height: (target.output_size.1 as u32).max(1),
        };
        self.ensure_fbo_sizes(gl, in_size, out_size);
        gl.disable(glow::SCISSOR_TEST);
        gl.bind_vertex_array(Some(self.vertex_array));

        self.run_pre_composite_passes(gl, &target, in_size, params);
        self.run_composite_pass(gl, in_size, out_size, params);
        if params.halo_intensity > 0.01 {
            self.run_border_h_pass(gl, in_size, out_size, params);
        }
        let final_ctx = HaloFinalCtx {
            in_size,
            out_size,
            scissor_enabled: target.scissor_enabled,
            target_fbo: target.target_fbo,
        };
        self.run_final_pass(gl, &final_ctx, params);
        Self::reset_gl_state(gl);
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            self.progs.destroy(gl);
            gl.delete_vertex_array(self.vertex_array);
            gl.delete_buffer(self.vbo);
            for fbo in self.fbos {
                gl.delete_framebuffer(fbo);
            }
            for texture in self.textures {
                gl.delete_texture(texture);
            }
        }
    }
}

/// Computes the working resolution for Halo's Linearize/Glow/Bloom/Scanline passes.
/// Sub-1080p sources (such as PC-98 640x400 or SD 640x480) are bilinearly pre-upscaled to
/// 1080p equivalent height (e.g. 1728x1080 for 640x400) so `fs_halo_composite.glsl`
/// does not collapse 400 lines down to 200 or snap horizontal text edges to coarse 640px texels.
pub fn halo_working_resolution(
    input_res: (u32, u32),
    allow_bilinear_preupscale: bool,
) -> (u32, u32) {
    let raw_w = input_res.0.max(1);
    let raw_h = input_res.1.max(1);
    if allow_bilinear_preupscale && raw_h < 1080 {
        let up_h = 1080u32;
        let up_w = ((raw_w as u64 * 1080 + (raw_h as u64 / 2)) / raw_h as u64).max(1) as u32;
        (up_w, up_h)
    } else {
        (raw_w, raw_h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_halo_working_resolution_preupscales_pc98_640x400() {
        assert_eq!(halo_working_resolution((640, 400), true), (1728, 1080));
        assert_eq!(halo_working_resolution((640, 480), true), (1440, 1080));
        assert_eq!(halo_working_resolution((1920, 1080), true), (1920, 1080));
        assert_eq!(halo_working_resolution((3840, 2160), true), (3840, 2160));
        assert_eq!(halo_working_resolution((640, 400), false), (640, 400));
    }

    #[test]
    fn test_halo_4k_scanline_profile_has_no_corner_banding() {
        fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
            let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }

        let source_y: f32 = 2160.0;
        let out_y: f32 = 2160.0;
        let sy = if source_y > 1080.0 {
            source_y / 540.0
        } else if source_y >= 360.0 {
            2.0
        } else {
            1.0
        };
        let scan_source_y = source_y / sy;
        assert_eq!(scan_source_y, 540.0);

        let scanline_rate = scan_source_y / out_y;
        let moire_factor = smoothstep(0.18, 0.45, scanline_rate);
        let bandlimit_mix = smoothstep(0.12, 0.22, scanline_rate);

        let mc: f32 = 0.18;
        let beam_min: f32 = 1.80;
        let beam_max: f32 = 1.65;
        let beam_size: f32 = 1.25;
        let b1 = mc.powf(1.8 + (0.4 - 1.8) * (beam_size / 2.0));
        let tmp = beam_min + (beam_max / beam_size.sqrt() - beam_min) * b1;

        let mid_scale = 7.0 / (1.0 + 0.6 * moire_factor);
        let trough = (2.0 * (-mid_scale * 0.25 * tmp * tmp).exp2()).clamp(0.10, 1.0);
        let trough_gamma = trough.powf(1.0 / 2.4) * (1.0 - moire_factor) + moire_factor;

        // Sweep sub-scanline phase f0 across [0, 1) as Warp() does from center to corners
        let mut min_cycle_avg = f32::MAX;
        let mut max_cycle_avg = f32::MIN;
        for step in 0..100 {
            let f0 = step as f32 / 100.0;
            let mut sum_gamma = 0.0f32;
            for row in 0..4 {
                let f = (f0 + row as f32 * scanline_rate).fract();
                let eff_scale1 = (6.0 + 2.0 * f) / (1.0 + 0.6 * moire_factor);
                let eff_scale2 = (6.0 + 2.0 * (1.0 - f)) / (1.0 + 0.6 * moire_factor);
                let w1 = (-eff_scale1 * (f * tmp).powi(2)).exp2();
                let w2 = (-eff_scale2 * ((1.0 - f) * tmp).powi(2)).exp2();
                let w_sum = w1 + w2;
                let w_raw = w_sum.min(1.0);
                let cos_wave = 0.5 + 0.5 * (std::f32::consts::TAU * f).cos();
                let w_cos = (trough_gamma + (1.0 - trough_gamma) * cos_wave).powf(2.4);
                let w_raw_atten = w_raw * (1.0 - moire_factor) + moire_factor;
                let target_sum = w_raw_atten * (1.0 - bandlimit_mix) + w_cos * bandlimit_mix;
                let display_val = (mc * target_sum).powf(1.0 / 2.4);
                sum_gamma += display_val;
            }
            let avg = sum_gamma / 4.0;
            min_cycle_avg = min_cycle_avg.min(avg);
            max_cycle_avg = max_cycle_avg.max(avg);
        }

        assert!(
            (max_cycle_avg - min_cycle_avg) < 1e-5,
            "4K scanline phase sweep should have zero macroscopic brightness banding, got diff {}",
            max_cycle_avg - min_cycle_avg
        );
    }
}
