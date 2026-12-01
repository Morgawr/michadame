use super::geometry::TexDims;
use super::programs::{
    bind_fbo_color_texture, compile_program, configure_tex_2d_sampling, create_fullscreen_quad,
    ShaderSourcePair, FS_FFT_BITREV, FS_FFT_BUTTERFLY, FS_FFT_EXTRACT, FS_FFT_INIT, FS_FFT_MASK,
    FS_FFT_SPECTRUM, VS_SRC,
};
use eframe::glow::{self, HasContext};

const BLIT_FS_SRC: &str = r#"#version 330 core
    in vec2 v_tc;
    out vec4 fragColor;
    uniform sampler2D tex;
    void main() {
        fragColor = texture(tex, v_tc);
    }
"#;

/// Per-frame request for `FftFilter::apply`.
#[derive(Clone, Copy, Debug)]
pub struct FftApplyRequest {
    pub input_texture: glow::Texture,
    pub orig_size: TexDims,
    pub mask_threshold: f32,
    pub black_threshold: f32,
    pub render_spectrum: bool,
}

#[derive(Clone, Copy)]
struct FftTexSpec {
    tex: glow::Texture,
    fbo: glow::Framebuffer,
    size: TexDims,
    internal_format: u32,
    format: u32,
    pixel_type: u32,
    filter: u32,
}

#[derive(Clone, Copy)]
struct ButterflyStep {
    read_idx: usize,
    write_idx: usize,
    stage: u32,
}

#[derive(Clone, Copy)]
enum FftDirection {
    Forward = 0,
    Inverse = 1,
}

#[derive(Clone, Copy)]
struct FftStageDims {
    fft: TexDims,
    stages_x: u32,
    stages_y: u32,
}

struct FftPrograms {
    init: glow::Program,
    butterfly: glow::Program,
    mask: glow::Program,
    extract: glow::Program,
    spectrum: glow::Program,
    blit: glow::Program,
    bitrev: glow::Program,
}

impl FftPrograms {
    unsafe fn compile_frag(gl: &glow::Context, fragment: &'static str) -> glow::Program {
        compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment,
            },
        )
    }

    unsafe fn bind_samplers_on(gl: &glow::Context, prog: glow::Program, bindings: &[(&str, i32)]) {
        gl.use_program(Some(prog));
        for &(name, unit) in bindings {
            gl.uniform_1_i32(gl.get_uniform_location(prog, name).as_ref(), unit);
        }
    }

    unsafe fn compile(gl: &glow::Context) -> Self {
        let progs = Self {
            init: Self::compile_frag(gl, FS_FFT_INIT),
            butterfly: Self::compile_frag(gl, FS_FFT_BUTTERFLY),
            mask: Self::compile_frag(gl, FS_FFT_MASK),
            extract: Self::compile_frag(gl, FS_FFT_EXTRACT),
            spectrum: Self::compile_frag(gl, FS_FFT_SPECTRUM),
            blit: Self::compile_frag(gl, BLIT_FS_SRC),
            bitrev: Self::compile_frag(gl, FS_FFT_BITREV),
        };
        Self::bind_samplers_on(gl, progs.blit, &[("tex", 0)]);
        Self::bind_samplers_on(gl, progs.bitrev, &[("input_texture", 0)]);
        Self::bind_samplers_on(gl, progs.init, &[("input_texture", 0)]);
        Self::bind_samplers_on(gl, progs.butterfly, &[("input_texture", 0)]);
        Self::bind_samplers_on(gl, progs.mask, &[("fft_texture", 0), ("mask_texture", 1)]);
        Self::bind_samplers_on(
            gl,
            progs.extract,
            &[("ifft_texture", 0), ("original_texture", 1)],
        );
        Self::bind_samplers_on(
            gl,
            progs.spectrum,
            &[("fft_texture", 0), ("mask_texture", 1)],
        );
        gl.use_program(None);
        progs
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        for prog in [
            self.init,
            self.butterfly,
            self.mask,
            self.extract,
            self.spectrum,
            self.blit,
            self.bitrev,
        ] {
            gl.delete_program(prog);
        }
    }
}

struct FftUniforms {
    init_fft_size: Option<glow::UniformLocation>,
    init_orig_size: Option<glow::UniformLocation>,
    init_log2_size: Option<glow::UniformLocation>,
    butterfly_axis: Option<glow::UniformLocation>,
    butterfly_stage: Option<glow::UniformLocation>,
    butterfly_direction: Option<glow::UniformLocation>,
    butterfly_fft_size: Option<glow::UniformLocation>,
    mask_fft_size: Option<glow::UniformLocation>,
    mask_threshold: Option<glow::UniformLocation>,
    extract_fft_size: Option<glow::UniformLocation>,
    extract_orig_size: Option<glow::UniformLocation>,
    extract_black_threshold: Option<glow::UniformLocation>,
    spectrum_fft_size: Option<glow::UniformLocation>,
    bitrev_fft_size: Option<glow::UniformLocation>,
    bitrev_log2_size: Option<glow::UniformLocation>,
}

impl FftUniforms {
    unsafe fn from_programs(gl: &glow::Context, p: &FftPrograms) -> Self {
        Self {
            init_fft_size: gl.get_uniform_location(p.init, "fft_size"),
            init_orig_size: gl.get_uniform_location(p.init, "orig_size"),
            init_log2_size: gl.get_uniform_location(p.init, "u_log2_size"),
            butterfly_axis: gl.get_uniform_location(p.butterfly, "axis"),
            butterfly_stage: gl.get_uniform_location(p.butterfly, "stage"),
            butterfly_direction: gl.get_uniform_location(p.butterfly, "direction"),
            butterfly_fft_size: gl.get_uniform_location(p.butterfly, "fft_size"),
            mask_fft_size: gl.get_uniform_location(p.mask, "fft_size"),
            mask_threshold: gl.get_uniform_location(p.mask, "mask_threshold"),
            extract_fft_size: gl.get_uniform_location(p.extract, "fft_size"),
            extract_orig_size: gl.get_uniform_location(p.extract, "orig_size"),
            extract_black_threshold: gl.get_uniform_location(p.extract, "black_threshold"),
            spectrum_fft_size: gl.get_uniform_location(p.spectrum, "fft_size"),
            bitrev_fft_size: gl.get_uniform_location(p.bitrev, "fft_size"),
            bitrev_log2_size: gl.get_uniform_location(p.bitrev, "u_log2_size"),
        }
    }
}

/// GPU-based 2D FFT filter with interactive mask editing.
/// Operates on decoded RGB textures: forward FFT → apply mask → inverse FFT.
/// Pads to power-of-2 internally and crops back after.
pub struct FftFilter {
    progs: FftPrograms,
    u: FftUniforms,

    // Two textures for ping-pong (RG32F for complex data)
    tex: [glow::Texture; 2],
    fbo: [glow::Framebuffer; 2],

    // Output texture and FBO (linear RGB, original resolution)
    output_tex: glow::Texture,
    output_fbo: glow::Framebuffer,

    // Spectrum visualization texture and FBO
    spectrum_tex: glow::Texture,
    spectrum_fbo: glow::Framebuffer,

    // Mask texture (R8, power-of-2 resolution)
    mask_tex: glow::Texture,

    // Geometry
    vertex_array: glow::VertexArray,
    vbo: glow::Buffer,

    // State tracking
    last_fft_size: TexDims,
    last_orig_size: TexDims,
    mask_generation: std::sync::atomic::AtomicU64,
}

fn fft_complex_texture_internal_format() -> u32 {
    glow::RG32F
}

fn fft_complex_texture_format() -> u32 {
    glow::RG
}

fn fft_output_texture_internal_format() -> u32 {
    glow::RGBA16F
}

fn next_power_of_2(n: u32) -> u32 {
    if n == 0 {
        return 1;
    }
    let mut v = n - 1;
    v |= v >> 1;
    v |= v >> 2;
    v |= v >> 4;
    v |= v >> 8;
    v |= v >> 16;
    v + 1
}

fn log2_u32(n: u32) -> u32 {
    31 - n.leading_zeros()
}

unsafe fn alloc_fbo_tex_target(gl: &glow::Context, spec: FftTexSpec) {
    gl.bind_texture(glow::TEXTURE_2D, Some(spec.tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        spec.internal_format as i32,
        spec.size.width as i32,
        spec.size.height as i32,
        0,
        spec.format,
        spec.pixel_type,
        None,
    );
    configure_tex_2d_sampling(gl, spec.filter);
    bind_fbo_color_texture(gl, spec.fbo, spec.tex);
}

unsafe fn alloc_mask_texture(gl: &glow::Context, mask_tex: glow::Texture, fft_size: TexDims) {
    let mask_data = vec![255u8; (fft_size.width * fft_size.height) as usize];
    gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
    gl.bind_texture(glow::TEXTURE_2D, Some(mask_tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::R8 as i32,
        fft_size.width as i32,
        fft_size.height as i32,
        0,
        glow::RED,
        glow::UNSIGNED_BYTE,
        Some(&mask_data),
    );
    configure_tex_2d_sampling(gl, glow::NEAREST);
}

impl FftFilter {
    pub fn new(gl: &glow::Context) -> Self {
        unsafe {
            let progs = FftPrograms::compile(gl);
            let u = FftUniforms::from_programs(gl, &progs);
            let (vertex_array, vbo) = create_fullscreen_quad(gl);

            Self {
                progs,
                u,
                tex: [gl.create_texture().unwrap(), gl.create_texture().unwrap()],
                fbo: [
                    gl.create_framebuffer().unwrap(),
                    gl.create_framebuffer().unwrap(),
                ],
                output_tex: gl.create_texture().unwrap(),
                output_fbo: gl.create_framebuffer().unwrap(),
                spectrum_tex: gl.create_texture().unwrap(),
                spectrum_fbo: gl.create_framebuffer().unwrap(),
                mask_tex: gl.create_texture().unwrap(),
                vertex_array,
                vbo,
                last_fft_size: TexDims::default(),
                last_orig_size: TexDims::default(),
                mask_generation: std::sync::atomic::AtomicU64::new(0),
            }
        }
    }

    pub fn mask_generation(&self) -> u64 {
        self.mask_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the power-of-2 FFT dimensions for a given input size.
    pub fn fft_dimensions(size: TexDims) -> (u32, u32) {
        (next_power_of_2(size.width), next_power_of_2(size.height))
    }

    /// Setup or resize internal textures/FBOs for the given dimensions.
    fn setup_resources(&mut self, gl: &glow::Context, fft_size: TexDims, orig_size: TexDims) {
        if self.last_fft_size == fft_size && self.last_orig_size == orig_size {
            return;
        }
        unsafe {
            for (&tex, &fbo) in self.tex.iter().zip(self.fbo.iter()) {
                alloc_fbo_tex_target(
                    gl,
                    FftTexSpec {
                        tex,
                        fbo,
                        size: fft_size,
                        internal_format: fft_complex_texture_internal_format(),
                        format: fft_complex_texture_format(),
                        pixel_type: glow::FLOAT,
                        filter: glow::NEAREST,
                    },
                );
            }
            self.alloc_output_and_aux_targets(gl, fft_size, orig_size);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        self.last_fft_size = fft_size;
        self.last_orig_size = orig_size;
        self.mask_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    unsafe fn alloc_output_and_aux_targets(
        &self,
        gl: &glow::Context,
        fft_size: TexDims,
        orig_size: TexDims,
    ) {
        // Output texture: extracted linear RGB in half-float to avoid banding.
        alloc_fbo_tex_target(
            gl,
            FftTexSpec {
                tex: self.output_tex,
                fbo: self.output_fbo,
                size: orig_size,
                internal_format: fft_output_texture_internal_format(),
                format: glow::RGBA,
                pixel_type: glow::UNSIGNED_BYTE,
                filter: glow::NEAREST,
            },
        );
        // Spectrum visualization texture (RGBA8, FFT resolution).
        alloc_fbo_tex_target(
            gl,
            FftTexSpec {
                tex: self.spectrum_tex,
                fbo: self.spectrum_fbo,
                size: fft_size,
                internal_format: glow::RGBA,
                format: glow::RGBA,
                pixel_type: glow::UNSIGNED_BYTE,
                filter: glow::LINEAR,
            },
        );
        alloc_mask_texture(gl, self.mask_tex, fft_size);
    }

    /// Upload mask data from CPU to GPU.
    pub fn upload_mask(&self, gl: &glow::Context, mask_data: &[u8], size: TexDims) {
        unsafe {
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.mask_tex));
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                size.width as i32,
                size.height as i32,
                glow::RED,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(mask_data),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        self.mask_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    unsafe fn butterfly_pass(&self, gl: &glow::Context, step: ButterflyStep) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo[step.write_idx]));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[step.read_idx]));
        gl.uniform_1_i32(self.u.butterfly_stage.as_ref(), step.stage as i32);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn run_butterfly_2d(
        &self,
        gl: &glow::Context,
        mut cur: usize,
        direction: FftDirection,
        dims: FftStageDims,
    ) -> usize {
        gl.use_program(Some(self.progs.butterfly));
        gl.uniform_2_i32(
            self.u.butterfly_fft_size.as_ref(),
            dims.fft.width as i32,
            dims.fft.height as i32,
        );
        gl.uniform_1_i32(self.u.butterfly_direction.as_ref(), direction as i32);

        for (axis, stages) in [(0, dims.stages_x), (1, dims.stages_y)] {
            gl.uniform_1_i32(self.u.butterfly_axis.as_ref(), axis);
            for stage in 1..=stages {
                let write_idx = 1 - cur;
                self.butterfly_pass(
                    gl,
                    ButterflyStep {
                        read_idx: cur,
                        write_idx,
                        stage,
                    },
                );
                cur = write_idx;
            }
        }
        cur
    }

    unsafe fn run_init_pass(
        &self,
        gl: &glow::Context,
        req: &FftApplyRequest,
        dims: FftStageDims,
    ) -> usize {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo[0]));
        gl.use_program(Some(self.progs.init));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(req.input_texture));
        gl.uniform_2_i32(
            self.u.init_fft_size.as_ref(),
            dims.fft.width as i32,
            dims.fft.height as i32,
        );
        gl.uniform_2_i32(
            self.u.init_orig_size.as_ref(),
            req.orig_size.width as i32,
            req.orig_size.height as i32,
        );
        gl.uniform_2_i32(
            self.u.init_log2_size.as_ref(),
            dims.stages_x as i32,
            dims.stages_y as i32,
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        0
    }

    unsafe fn run_spectrum_pass(&self, gl: &glow::Context, cur: usize, fft_size: TexDims) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.spectrum_fbo));
        gl.use_program(Some(self.progs.spectrum));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[cur]));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.mask_tex));
        gl.uniform_2_i32(
            self.u.spectrum_fft_size.as_ref(),
            fft_size.width as i32,
            fft_size.height as i32,
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn run_mask_pass(
        &self,
        gl: &glow::Context,
        cur: usize,
        mask_threshold: f32,
        fft_size: TexDims,
    ) -> usize {
        let mask_dst = 1 - cur;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo[mask_dst]));
        gl.use_program(Some(self.progs.mask));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[cur]));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.mask_tex));
        gl.uniform_2_i32(
            self.u.mask_fft_size.as_ref(),
            fft_size.width as i32,
            fft_size.height as i32,
        );
        gl.uniform_1_f32(self.u.mask_threshold.as_ref(), mask_threshold);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        mask_dst
    }

    unsafe fn run_bitrev_pass(&self, gl: &glow::Context, cur: usize, dims: FftStageDims) -> usize {
        let bitrev_dst = 1 - cur;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo[bitrev_dst]));
        gl.use_program(Some(self.progs.bitrev));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[cur]));
        gl.uniform_2_i32(
            self.u.bitrev_fft_size.as_ref(),
            dims.fft.width as i32,
            dims.fft.height as i32,
        );
        gl.uniform_2_i32(
            self.u.bitrev_log2_size.as_ref(),
            dims.stages_x as i32,
            dims.stages_y as i32,
        );
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        bitrev_dst
    }

    unsafe fn run_extract_pass(
        &self,
        gl: &glow::Context,
        cur: usize,
        req: &FftApplyRequest,
        fft_size: TexDims,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.output_fbo));
        gl.viewport(
            0,
            0,
            req.orig_size.width as i32,
            req.orig_size.height as i32,
        );
        gl.use_program(Some(self.progs.extract));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[cur]));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(req.input_texture));
        gl.uniform_2_i32(
            self.u.extract_fft_size.as_ref(),
            fft_size.width as i32,
            fft_size.height as i32,
        );
        gl.uniform_2_i32(
            self.u.extract_orig_size.as_ref(),
            req.orig_size.width as i32,
            req.orig_size.height as i32,
        );
        gl.uniform_1_f32(self.u.extract_black_threshold.as_ref(), req.black_threshold);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn cleanup_apply_state(gl: &glow::Context) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.bind_vertex_array(None);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, None);
    }

    /// Apply the FFT filter to the input texture. Returns the output texture.
    pub fn apply(&mut self, gl: &glow::Context, req: FftApplyRequest) -> glow::Texture {
        let fft_size = TexDims::from(Self::fft_dimensions(req.orig_size));
        self.setup_resources(gl, fft_size, req.orig_size);
        let dims = FftStageDims {
            fft: fft_size,
            stages_x: log2_u32(fft_size.width),
            stages_y: log2_u32(fft_size.height),
        };

        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.bind_vertex_array(Some(self.vertex_array));
            gl.viewport(0, 0, fft_size.width as i32, fft_size.height as i32);

            let mut cur = self.run_init_pass(gl, &req, dims);
            cur = self.run_butterfly_2d(gl, cur, FftDirection::Forward, dims);
            if req.render_spectrum {
                self.run_spectrum_pass(gl, cur, fft_size);
            }
            cur = self.run_mask_pass(gl, cur, req.mask_threshold, fft_size);
            cur = self.run_bitrev_pass(gl, cur, dims);
            cur = self.run_butterfly_2d(gl, cur, FftDirection::Inverse, dims);
            self.run_extract_pass(gl, cur, &req, fft_size);
            Self::cleanup_apply_state(gl);
        }

        self.output_tex
    }

    /// Blit a texture to the current framebuffer/viewport.
    /// Used by the mask editor to display the spectrum preview.
    pub fn blit_texture(&self, gl: &glow::Context, texture: glow::Texture) {
        unsafe {
            gl.use_program(Some(self.progs.blit));
            gl.bind_vertex_array(Some(self.vertex_array));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_vertex_array(None);
        }
    }

    /// Returns the spectrum visualization texture (FFT resolution).
    pub fn spectrum_texture(&self) -> glow::Texture {
        self.spectrum_tex
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            self.progs.destroy(gl);
            for tex in [
                self.tex[0],
                self.tex[1],
                self.output_tex,
                self.spectrum_tex,
                self.mask_tex,
            ] {
                gl.delete_texture(tex);
            }
            for fbo in [self.fbo[0], self.fbo[1], self.output_fbo, self.spectrum_fbo] {
                gl.delete_framebuffer(fbo);
            }
            gl.delete_vertex_array(self.vertex_array);
            gl.delete_buffer(self.vbo);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_next_power_of_2() {
        assert_eq!(next_power_of_2(0), 1);
        assert_eq!(next_power_of_2(1), 1);
        assert_eq!(next_power_of_2(2), 2);
        assert_eq!(next_power_of_2(3), 4);
        assert_eq!(next_power_of_2(4), 4);
        assert_eq!(next_power_of_2(5), 8);
        assert_eq!(next_power_of_2(255), 256);
        assert_eq!(next_power_of_2(256), 256);
        assert_eq!(next_power_of_2(257), 512);
        assert_eq!(next_power_of_2(1000), 1024);
        assert_eq!(next_power_of_2(1024), 1024);
        assert_eq!(next_power_of_2(1920), 2048);
    }

    #[test]
    fn test_log2_u32() {
        assert_eq!(log2_u32(1), 0);
        assert_eq!(log2_u32(2), 1);
        assert_eq!(log2_u32(4), 2);
        assert_eq!(log2_u32(8), 3);
        assert_eq!(log2_u32(16), 4);
        assert_eq!(log2_u32(256), 8);
        assert_eq!(log2_u32(1024), 10);
        assert_eq!(log2_u32(2048), 11);
    }

    #[test]
    fn test_fft_output_uses_high_precision_texture() {
        assert_eq!(fft_output_texture_internal_format(), glow::RGBA16F);
        assert_eq!(fft_complex_texture_internal_format(), glow::RG32F);
        assert_eq!(fft_complex_texture_format(), glow::RG);
    }

    #[test]
    fn test_constant_step_bit_reverse_matches_reference() {
        fn bit_reverse_loop(mut x: u32, bits: u32) -> u32 {
            let mut result = 0u32;
            for _ in 0..bits {
                result = (result << 1) | (x & 1);
                x >>= 1;
            }
            result
        }

        fn bit_reverse_mask(mut x: u32, bits: u32) -> u32 {
            if bits == 0 {
                return 0;
            }
            x = ((x & 0x5555_5555) << 1) | ((x >> 1) & 0x5555_5555);
            x = ((x & 0x3333_3333) << 2) | ((x >> 2) & 0x3333_3333);
            x = ((x & 0x0F0F_0F0F) << 4) | ((x >> 4) & 0x0F0F_0F0F);
            x = ((x & 0x00FF_00FF) << 8) | ((x >> 8) & 0x00FF_00FF);
            let rev32 = x.rotate_right(16);
            rev32 >> (32 - bits)
        }

        for bits in 0..=12 {
            let limit = 1u32 << bits;
            for idx in 0..limit {
                assert_eq!(
                    bit_reverse_mask(idx, bits),
                    bit_reverse_loop(idx, bits),
                    "Mismatch at idx={idx}, bits={bits}"
                );
            }
        }
    }

    #[test]
    fn test_fft_dimensions_already_power_of_2() {
        assert_eq!(
            FftFilter::fft_dimensions(TexDims::from((256, 256))),
            (256, 256)
        );
        assert_eq!(
            FftFilter::fft_dimensions(TexDims::from((1024, 512))),
            (1024, 512)
        );
    }

    #[test]
    fn test_fft_dimensions_non_power_of_2() {
        assert_eq!(
            FftFilter::fft_dimensions(TexDims::from((640, 480))),
            (1024, 512)
        );
        assert_eq!(
            FftFilter::fft_dimensions(TexDims::from((720, 480))),
            (1024, 512)
        );
        assert_eq!(
            FftFilter::fft_dimensions(TexDims::from((1920, 1080))),
            (2048, 2048)
        );
        assert_eq!(
            FftFilter::fft_dimensions(TexDims::from((1600, 1200))),
            (2048, 2048)
        );
    }

    #[test]
    fn test_fft_dimensions_small() {
        assert_eq!(FftFilter::fft_dimensions(TexDims::from((1, 1))), (1, 1));
        assert_eq!(FftFilter::fft_dimensions(TexDims::from((3, 5))), (4, 8));
    }
}
