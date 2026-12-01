use super::geometry::TexDims;
use super::programs::{
    bind_fbo_color_texture, compile_program, configure_tex_2d_sampling, create_fullscreen_quad,
    ShaderSourcePair, VS_SRC,
};
use eframe::glow::{self, HasContext};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Anime4kVariant {
    Small,
    Medium,
    Large,
}

/// Per-frame upscale request for `Anime4kUpscaler::upscale`.
#[derive(Clone, Copy, Debug)]
pub struct Anime4kUpscaleRequest {
    pub input_tex: glow::Texture,
    pub source: TexDims,
    pub target: TexDims,
}

#[derive(Clone, Copy)]
struct CascadePassTarget {
    size: TexDims,
    is_last: bool,
}

#[derive(Clone, Copy)]
struct Anime4kPassCtx {
    pass_idx: usize,
    input_tex: glow::Texture,
    target_size: TexDims,
}

struct SavedGlState {
    draw_fbo: i32,
    vao: i32,
    blend_enabled: bool,
}

impl SavedGlState {
    unsafe fn capture(gl: &glow::Context) -> Self {
        let mut draw_fbo = [0; 1];
        gl.get_parameter_i32_slice(glow::DRAW_FRAMEBUFFER_BINDING, &mut draw_fbo);
        let vao = gl.get_parameter_i32(glow::VERTEX_ARRAY_BINDING);
        let blend_enabled = gl.is_enabled(glow::BLEND);
        gl.disable(glow::BLEND);
        Self {
            draw_fbo: draw_fbo[0],
            vao,
            blend_enabled,
        }
    }

    unsafe fn restore(self, gl: &glow::Context) {
        let fbo = std::num::NonZero::new(self.draw_fbo as u32)
            .map(|nz| glow::Framebuffer::from(glow::NativeFramebuffer(nz)));
        gl.bind_framebuffer(glow::FRAMEBUFFER, fbo);

        let vao = std::num::NonZero::new(self.vao as u32)
            .map(|nz| glow::VertexArray::from(glow::NativeVertexArray(nz)));
        gl.bind_vertex_array(vao);

        if self.blend_enabled {
            gl.enable(glow::BLEND);
        }
    }
}

unsafe fn alloc_cascade_pass_target(
    gl: &glow::Context,
    tex: glow::Texture,
    fbo: glow::Framebuffer,
    target: CascadePassTarget,
) {
    let (internal_fmt, pixel_ty) = if target.is_last {
        (glow::RGBA8 as i32, glow::UNSIGNED_BYTE)
    } else {
        (glow::RGBA16F as i32, glow::HALF_FLOAT)
    };
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        internal_fmt,
        target.size.width as i32,
        target.size.height as i32,
        0,
        glow::RGBA,
        pixel_ty,
        None,
    );
    configure_tex_2d_sampling(gl, glow::LINEAR);
    bind_fbo_color_texture(gl, fbo, tex);
}

struct CascadeData {
    fbos: Vec<glow::Framebuffer>,
    texs: Vec<glow::Texture>,
    input_size: TexDims,
}

impl CascadeData {
    unsafe fn new(gl: &glow::Context, input_size: TexDims, num_passes: usize) -> Self {
        let texs: Vec<glow::Texture> = (0..num_passes)
            .map(|_| gl.create_texture().unwrap())
            .collect();
        let fbos: Vec<glow::Framebuffer> = (0..num_passes)
            .map(|_| gl.create_framebuffer().unwrap())
            .collect();

        let mut data = Self {
            fbos,
            texs,
            input_size: TexDims::default(),
        };
        data.setup_textures(gl, input_size);
        data
    }

    unsafe fn setup_textures(&mut self, gl: &glow::Context, input_size: TexDims) {
        let out_size = TexDims {
            width: input_size.width * 2,
            height: input_size.height * 2,
        };
        let last_idx = self.texs.len().saturating_sub(1);
        for (i, (&tex, &fbo)) in self.texs.iter().zip(self.fbos.iter()).enumerate() {
            let is_last = i == last_idx;
            let target = CascadePassTarget {
                size: if is_last { out_size } else { input_size },
                is_last,
            };
            alloc_cascade_pass_target(gl, tex, fbo, target);
        }
        self.input_size = input_size;
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        for &tex in &self.texs {
            gl.delete_texture(tex);
        }
        for &fbo in &self.fbos {
            gl.delete_framebuffer(fbo);
        }
    }
}

struct PassUniforms {
    input_tex: Option<glow::UniformLocation>,
    main_tex: Option<glow::UniformLocation>,
    save_bindings: Vec<(u32, usize)>,
}

const SMALL_SOURCES: &[&str] = &[
    include_str!("../shaders/fs_anime4k_small_in.glsl"),
    include_str!("../shaders/fs_anime4k_small_conv2.glsl"),
    include_str!("../shaders/fs_anime4k_small_conv3.glsl"),
    include_str!("../shaders/fs_anime4k_small_conv4.glsl"),
    include_str!("../shaders/fs_anime4k_small_out.glsl"),
];

const MEDIUM_SOURCES: &[&str] = &[
    include_str!("../shaders/fs_anime4k_medium_in.glsl"),
    include_str!("../shaders/fs_anime4k_medium_conv2.glsl"),
    include_str!("../shaders/fs_anime4k_medium_conv3.glsl"),
    include_str!("../shaders/fs_anime4k_medium_conv4.glsl"),
    include_str!("../shaders/fs_anime4k_medium_conv5.glsl"),
    include_str!("../shaders/fs_anime4k_medium_conv6.glsl"),
    include_str!("../shaders/fs_anime4k_medium_conv7.glsl"),
    include_str!("../shaders/fs_anime4k_medium_conv8.glsl"),
    include_str!("../shaders/fs_anime4k_medium_out.glsl"),
];

const LARGE_SOURCES: &[&str] = &[
    include_str!("../shaders/fs_anime4k_large_in.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv2.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv3.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv4.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv5.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv6.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv7.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv8.glsl"),
    include_str!("../shaders/fs_anime4k_large_conv9.glsl"),
    include_str!("../shaders/fs_anime4k_large_out.glsl"),
];

const SMALL_SAVES: &[&str] = &[
    "conv2d_tf",
    "conv2d_1_tf",
    "conv2d_2_tf",
    "conv2d_last_tf",
    "MAIN",
];

const MEDIUM_SAVES: &[&str] = &[
    "conv2d_tf",
    "conv2d_1_tf",
    "conv2d_2_tf",
    "conv2d_3_tf",
    "conv2d_4_tf",
    "conv2d_5_tf",
    "conv2d_6_tf",
    "conv2d_last_tf",
    "MAIN",
];

const LARGE_SAVES: &[&str] = &[
    "conv2d_tf",
    "conv2d_tf1",
    "conv2d_1_tf",
    "conv2d_1_tf1",
    "conv2d_2_tf",
    "conv2d_2_tf1",
    "conv2d_last_tf",
    "conv2d_last_tf1",
    "conv2d_last_tf2",
    "MAIN",
];

fn variant_shaders(variant: Anime4kVariant) -> (&'static [&'static str], &'static [&'static str]) {
    match variant {
        Anime4kVariant::Small => (SMALL_SOURCES, SMALL_SAVES),
        Anime4kVariant::Medium => (MEDIUM_SOURCES, MEDIUM_SAVES),
        Anime4kVariant::Large => (LARGE_SOURCES, LARGE_SAVES),
    }
}

unsafe fn bind_prior_save_uniforms(
    gl: &glow::Context,
    prog: glow::Program,
    prior_saves: &[&str],
) -> Vec<(u32, usize)> {
    let mut bind_unit = 2u32;
    prior_saves
        .iter()
        .enumerate()
        .filter_map(|(pass_idx, name)| {
            let loc = gl.get_uniform_location(prog, name)?;
            gl.uniform_1_i32(Some(&loc), bind_unit as i32);
            let binding = (bind_unit, pass_idx);
            bind_unit += 1;
            Some(binding)
        })
        .collect()
}

unsafe fn compile_anime4k_pass(
    gl: &glow::Context,
    fragment: &'static str,
    prior_saves: &[&str],
) -> (glow::Program, PassUniforms) {
    let prog = compile_program(
        gl,
        ShaderSourcePair {
            vertex: VS_SRC,
            fragment,
        },
    );
    let input_tex = gl.get_uniform_location(prog, "input_tex");
    let main_tex = gl.get_uniform_location(prog, "MAIN");

    gl.use_program(Some(prog));
    if let Some(ref loc) = input_tex {
        gl.uniform_1_i32(Some(loc), 1);
    }
    if let Some(ref loc) = main_tex {
        gl.uniform_1_i32(Some(loc), 1);
    }

    let save_bindings = bind_prior_save_uniforms(gl, prog, prior_saves);
    (
        prog,
        PassUniforms {
            input_tex,
            main_tex,
            save_bindings,
        },
    )
}

struct Anime4kGpu {
    programs: Vec<glow::Program>,
    pass_uniforms: Vec<PassUniforms>,
    passes: usize,
    cascades: Vec<CascadeData>,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
}

impl Anime4kGpu {
    unsafe fn new(gl: &glow::Context, variant: Anime4kVariant) -> Self {
        let (sources, save_names) = variant_shaders(variant);
        let (programs, pass_uniforms): (Vec<_>, Vec<_>) = sources
            .iter()
            .enumerate()
            .map(|(i, &src)| compile_anime4k_pass(gl, src, &save_names[..i]))
            .unzip();
        gl.use_program(None);

        let (vao, vbo) = create_fullscreen_quad(gl);
        Self {
            passes: programs.len(),
            programs,
            pass_uniforms,
            cascades: Vec::new(),
            vao,
            vbo,
        }
    }

    unsafe fn ensure_cascade(&mut self, gl: &glow::Context, idx: usize, input_size: TexDims) {
        if idx >= self.cascades.len() {
            self.cascades
                .push(CascadeData::new(gl, input_size, self.passes));
        } else if self.cascades[idx].input_size != input_size {
            self.cascades[idx].setup_textures(gl, input_size);
        }
    }

    unsafe fn run_pass(&self, gl: &glow::Context, cascade: &CascadeData, ctx: Anime4kPassCtx) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(cascade.fbos[ctx.pass_idx]));
        gl.viewport(
            0,
            0,
            ctx.target_size.width as i32,
            ctx.target_size.height as i32,
        );
        gl.use_program(Some(self.programs[ctx.pass_idx]));

        let uniforms = &self.pass_uniforms[ctx.pass_idx];
        if uniforms.input_tex.is_some() || uniforms.main_tex.is_some() {
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(ctx.input_tex));
        }

        for &(bind_unit, save_idx) in &uniforms.save_bindings {
            gl.active_texture(glow::TEXTURE0 + bind_unit);
            gl.bind_texture(glow::TEXTURE_2D, Some(cascade.texs[save_idx]));
        }

        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn run_cascade(
        &self,
        gl: &glow::Context,
        cascade_idx: usize,
        input_tex: glow::Texture,
        input_size: TexDims,
    ) -> glow::Texture {
        let cascade = &self.cascades[cascade_idx];
        let out_size = TexDims {
            width: input_size.width * 2,
            height: input_size.height * 2,
        };
        for pass_idx in 0..self.passes {
            let target_size = if pass_idx == self.passes - 1 {
                out_size
            } else {
                input_size
            };
            let ctx = Anime4kPassCtx {
                pass_idx,
                input_tex,
                target_size,
            };
            self.run_pass(gl, cascade, ctx);
        }
        cascade.texs[self.passes - 1]
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        for &prog in &self.programs {
            gl.delete_program(prog);
        }
        gl.delete_vertex_array(self.vao);
        gl.delete_buffer(self.vbo);
        for cascade in &self.cascades {
            cascade.destroy(gl);
        }
    }
}

pub struct Anime4kUpscaler {
    variant: Anime4kVariant,
    gpu: Option<Anime4kGpu>,
}

fn needs_another_cascade(current: TexDims, target: TexDims) -> bool {
    current.width * 6 < target.width * 5 && current.height * 6 < target.height * 5
}

impl Anime4kUpscaler {
    pub fn new(_gl: &glow::Context, variant: Anime4kVariant) -> Self {
        Self { variant, gpu: None }
    }

    pub fn get_upscaled_size(&self, source: TexDims, target: TexDims) -> (u32, u32) {
        super::geometry::anime4k_size(source.as_tuple(), target.as_tuple())
    }

    pub fn upscale(
        &mut self,
        gl: &glow::Context,
        req: Anime4kUpscaleRequest,
    ) -> (glow::Texture, u32, u32) {
        let mut input_tex = req.input_tex;
        let mut current = req.source;

        unsafe {
            let variant = self.variant;
            let gpu = self.gpu.get_or_insert_with(|| Anime4kGpu::new(gl, variant));
            let saved = SavedGlState::capture(gl);

            gl.bind_vertex_array(Some(gpu.vao));
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
            configure_tex_2d_sampling(gl, glow::LINEAR);

            let mut cascade_idx = 0;
            while needs_another_cascade(current, req.target) {
                gpu.ensure_cascade(gl, cascade_idx, current);
                input_tex = gpu.run_cascade(gl, cascade_idx, input_tex, current);
                current = TexDims {
                    width: current.width * 2,
                    height: current.height * 2,
                };
                cascade_idx += 1;
            }

            for unit in (0..=8).rev() {
                gl.active_texture(glow::TEXTURE0 + unit);
                gl.bind_texture(glow::TEXTURE_2D, None);
            }
            gl.use_program(None);
            saved.restore(gl);

            (input_tex, current.width, current.height)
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
