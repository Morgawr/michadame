use super::geometry::TexDims;
use super::programs::{
    bind_fbo_color_texture, compile_program, configure_tex_2d_sampling, create_fullscreen_quad,
    ShaderSourcePair, VS_SRC,
};
use eframe::glow::{self, HasContext};

/// Default RCAS sharpening intensity on a 0.0..=1.0 scale (~AMD's 0.2-stop recommendation).
pub const DEFAULT_FSR1_SHARPNESS: f32 = 0.85;

/// Live execution telemetry recorded whenever FSR 1.0 runs on the GPU.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fsr1RunInfo {
    pub input_size: (u32, u32),
    pub output_size: (u32, u32),
    pub easu_ran: bool,
    pub rcas_sharpness: f32,
    pub run_count: u64,
}

/// Per-frame upscale request for `Fsr1Upscaler::upscale`.
#[derive(Clone, Copy, Debug)]
pub struct Fsr1UpscaleRequest {
    pub input_tex: glow::Texture,
    pub source: TexDims,
    pub target: TexDims,
    pub sharpness: f32,
}

#[derive(Clone, Copy)]
struct Fsr1PassPlan {
    input_tex: glow::Texture,
    output: TexDims,
    run_easu: bool,
    rcas_sharpness: f32,
}

#[derive(Clone, Copy)]
struct RcasPassParams {
    input_tex: glow::Texture,
    sharpness: f32,
    input_is_linear: bool,
}

struct SavedFsr1GlState {
    draw_fbo: i32,
    vao: i32,
    viewport: [i32; 4],
    blend_enabled: bool,
}

impl SavedFsr1GlState {
    unsafe fn capture(gl: &glow::Context) -> Self {
        let mut draw_fbo = [0i32; 1];
        gl.get_parameter_i32_slice(glow::DRAW_FRAMEBUFFER_BINDING, &mut draw_fbo);
        let vao = gl.get_parameter_i32(glow::VERTEX_ARRAY_BINDING);
        let mut viewport = [0i32; 4];
        gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
        let blend_enabled = gl.is_enabled(glow::BLEND);
        gl.disable(glow::BLEND);
        Self {
            draw_fbo: draw_fbo[0],
            vao,
            viewport,
            blend_enabled,
        }
    }

    unsafe fn restore(self, gl: &glow::Context) {
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.active_texture(glow::TEXTURE0);
        gl.use_program(None);

        let fbo = std::num::NonZero::new(self.draw_fbo as u32)
            .map(|nz| glow::Framebuffer::from(glow::NativeFramebuffer(nz)));
        gl.bind_framebuffer(glow::FRAMEBUFFER, fbo);

        let vao = std::num::NonZero::new(self.vao as u32)
            .map(|nz| glow::VertexArray::from(glow::NativeVertexArray(nz)));
        gl.bind_vertex_array(vao);

        gl.viewport(
            self.viewport[0],
            self.viewport[1],
            self.viewport[2],
            self.viewport[3],
        );
        if self.blend_enabled {
            gl.enable(glow::BLEND);
        }
    }
}

fn sanitize_sharpness(sharpness: f32) -> f32 {
    if sharpness.is_finite() {
        sharpness.clamp(0.0, 1.0)
    } else {
        DEFAULT_FSR1_SHARPNESS
    }
}

unsafe fn compile_bound_input_program(gl: &glow::Context, fragment: &'static str) -> glow::Program {
    let prog = compile_program(
        gl,
        ShaderSourcePair {
            vertex: VS_SRC,
            fragment,
        },
    );
    gl.use_program(Some(prog));
    if let Some(loc) = gl.get_uniform_location(prog, "input_tex") {
        gl.uniform_1_i32(Some(&loc), 1);
    }
    prog
}

struct Fsr1Gpu {
    easu_prog: glow::Program,
    easu_output_size_loc: Option<glow::UniformLocation>,
    rcas_prog: glow::Program,
    rcas_sharpness_loc: Option<glow::UniformLocation>,
    rcas_input_is_linear_loc: Option<glow::UniformLocation>,
    easu_fbo: glow::Framebuffer,
    easu_tex: glow::Texture,
    rcas_fbo: glow::Framebuffer,
    rcas_tex: glow::Texture,
    output_size: TexDims,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
}

impl Fsr1Gpu {
    unsafe fn new(gl: &glow::Context) -> Self {
        let easu_prog =
            compile_bound_input_program(gl, include_str!("../shaders/fs_fsr1_easu.glsl"));
        let easu_output_size_loc = gl.get_uniform_location(easu_prog, "output_size");

        let rcas_prog =
            compile_bound_input_program(gl, include_str!("../shaders/fs_fsr1_rcas.glsl"));
        let rcas_sharpness_loc = gl.get_uniform_location(rcas_prog, "rcas_sharpness");
        let rcas_input_is_linear_loc = gl.get_uniform_location(rcas_prog, "input_is_linear");
        gl.use_program(None);

        let (vao, vbo) = create_fullscreen_quad(gl);
        Self {
            easu_prog,
            easu_output_size_loc,
            rcas_prog,
            rcas_sharpness_loc,
            rcas_input_is_linear_loc,
            easu_fbo: gl.create_framebuffer().unwrap(),
            easu_tex: gl.create_texture().unwrap(),
            rcas_fbo: gl.create_framebuffer().unwrap(),
            rcas_tex: gl.create_texture().unwrap(),
            output_size: TexDims::default(),
            vao,
            vbo,
        }
    }

    unsafe fn ensure_targets(&mut self, gl: &glow::Context, output: TexDims) {
        if self.output_size == output {
            return;
        }
        for &(tex, fbo) in &[
            (self.easu_tex, self.easu_fbo),
            (self.rcas_tex, self.rcas_fbo),
        ] {
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA16F as i32,
                output.width as i32,
                output.height as i32,
                0,
                glow::RGBA,
                glow::HALF_FLOAT,
                None,
            );
            configure_tex_2d_sampling(gl, glow::LINEAR);
            bind_fbo_color_texture(gl, fbo, tex);
        }
        self.output_size = output;
    }

    unsafe fn run_easu(
        &self,
        gl: &glow::Context,
        input_tex: glow::Texture,
        output: TexDims,
    ) -> glow::Texture {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.easu_fbo));
        gl.use_program(Some(self.easu_prog));
        gl.uniform_2_f32(
            self.easu_output_size_loc.as_ref(),
            output.width as f32,
            output.height as f32,
        );
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        self.easu_tex
    }

    unsafe fn run_rcas(&self, gl: &glow::Context, pass: RcasPassParams) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.rcas_fbo));
        gl.use_program(Some(self.rcas_prog));
        gl.uniform_1_f32(self.rcas_sharpness_loc.as_ref(), pass.sharpness);
        gl.uniform_1_i32(
            self.rcas_input_is_linear_loc.as_ref(),
            i32::from(pass.input_is_linear),
        );
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(pass.input_tex));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn execute_plan(&mut self, gl: &glow::Context, plan: Fsr1PassPlan) -> glow::Texture {
        self.ensure_targets(gl, plan.output);
        gl.bind_vertex_array(Some(self.vao));
        gl.viewport(0, 0, plan.output.width as i32, plan.output.height as i32);

        let rcas_input_tex = if plan.run_easu {
            self.run_easu(gl, plan.input_tex, plan.output)
        } else {
            plan.input_tex
        };
        self.run_rcas(
            gl,
            RcasPassParams {
                input_tex: rcas_input_tex,
                sharpness: plan.rcas_sharpness,
                input_is_linear: !plan.run_easu,
            },
        );
        self.rcas_tex
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.easu_prog);
        gl.delete_program(self.rcas_prog);
        gl.delete_texture(self.easu_tex);
        gl.delete_framebuffer(self.easu_fbo);
        gl.delete_texture(self.rcas_tex);
        gl.delete_framebuffer(self.rcas_fbo);
        gl.delete_vertex_array(self.vao);
        gl.delete_buffer(self.vbo);
    }
}

pub struct Fsr1Upscaler {
    gpu: Option<Fsr1Gpu>,
    last_run: Option<Fsr1RunInfo>,
    run_count: u64,
}

impl Fsr1Upscaler {
    pub fn new(_gl: &glow::Context) -> Self {
        Self {
            gpu: None,
            last_run: None,
            run_count: 0,
        }
    }

    pub fn last_run(&self) -> Option<Fsr1RunInfo> {
        self.last_run
    }

    pub fn get_upscaled_size(&self, source: TexDims, target: TexDims) -> (u32, u32) {
        super::geometry::fsr1_size(source.as_tuple(), target.as_tuple())
    }

    pub fn upscale(
        &mut self,
        gl: &glow::Context,
        req: Fsr1UpscaleRequest,
    ) -> (glow::Texture, u32, u32) {
        let output = TexDims::from(self.get_upscaled_size(req.source, req.target));
        let invalid = output.width == 0
            || output.height == 0
            || req.source.width == 0
            || req.source.height == 0;
        if invalid {
            return (req.input_tex, req.source.width, req.source.height);
        }

        let plan = Fsr1PassPlan {
            input_tex: req.input_tex,
            output,
            run_easu: output.width > req.source.width || output.height > req.source.height,
            rcas_sharpness: sanitize_sharpness(req.sharpness),
        };
        unsafe {
            let saved = SavedFsr1GlState::capture(gl);
            let gpu = self.gpu.get_or_insert_with(|| Fsr1Gpu::new(gl));
            let out_tex = gpu.execute_plan(gl, plan);
            saved.restore(gl);

            self.run_count = self.run_count.wrapping_add(1);
            self.last_run = Some(Fsr1RunInfo {
                input_size: req.source.as_tuple(),
                output_size: output.as_tuple(),
                easu_ran: plan.run_easu,
                rcas_sharpness: plan.rcas_sharpness,
                run_count: self.run_count,
            });
            (out_tex, output.width, output.height)
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        if let Some(ref gpu) = self.gpu {
            unsafe {
                gpu.destroy(gl);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_sharpness_clamps_and_replaces_non_finite() {
        assert_eq!(sanitize_sharpness(0.5), 0.5);
        assert_eq!(sanitize_sharpness(-1.0), 0.0);
        assert_eq!(sanitize_sharpness(2.5), 1.0);
        assert_eq!(sanitize_sharpness(f32::NAN), DEFAULT_FSR1_SHARPNESS);
        assert_eq!(sanitize_sharpness(f32::INFINITY), DEFAULT_FSR1_SHARPNESS);
    }
}
