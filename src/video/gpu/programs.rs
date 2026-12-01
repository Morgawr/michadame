use eframe::glow::{self, HasContext};

pub const VS_SRC: &str = include_str!("../shaders/vs_src.glsl");
pub const FS_YUV_PLANAR: &str = include_str!("../shaders/fs_yuv_planar.glsl");
pub const FS_YUYV_PACKED: &str = include_str!("../shaders/fs_yuyv_packed.glsl");
pub const FS_MEDIAN_3X1: &str = include_str!("../shaders/fs_median_3x1.glsl");
pub const FS_DEINTERLACE: &str = include_str!("../shaders/fs_deinterlace.glsl");
pub const FS_PIXELATE: &str = include_str!("../shaders/fs_pixelate.glsl");
pub const FS_PASSTHROUGH: &str = include_str!("../shaders/fs_passthrough.glsl");
pub const FS_FINAL: &str = include_str!("../shaders/fs_final.glsl");
pub const FS_FFT_INIT: &str = include_str!("../shaders/fs_fft_init.glsl");
pub const FS_FFT_BUTTERFLY: &str = include_str!("../shaders/fs_fft_butterfly.glsl");
pub const FS_FFT_MASK: &str = include_str!("../shaders/fs_fft_mask.glsl");
pub const FS_FFT_EXTRACT: &str = include_str!("../shaders/fs_fft_extract.glsl");
pub const FS_FFT_SPECTRUM: &str = include_str!("../shaders/fs_fft_spectrum.glsl");
pub const FS_FFT_BITREV: &str = include_str!("../shaders/fs_fft_bitrev.glsl");
pub const FS_HALO_LINEARIZE: &str = include_str!("../shaders/fs_halo_linearize.glsl");
pub const FS_HALO_GLOW_H: &str = include_str!("../shaders/fs_halo_glow_h.glsl");
pub const FS_HALO_GLOW_V: &str = include_str!("../shaders/fs_halo_glow_v.glsl");
pub const FS_HALO_BLOOM_H: &str = include_str!("../shaders/fs_halo_bloom_h.glsl");
pub const FS_HALO_BLOOM_V: &str = include_str!("../shaders/fs_halo_bloom_v.glsl");
pub const FS_HALO_COMPOSITE: &str = include_str!("../shaders/fs_halo_composite.glsl");
pub const FS_HALO_FINAL: &str = include_str!("../shaders/fs_halo_final.glsl");
pub const FS_CATHODE_INTERFERENCE: &str = include_str!("../shaders/fs_cathode_interference.glsl");
pub const FS_AUDIO_REACTIVE: &str = include_str!("../shaders/fs_audio_reactive.glsl");
pub const FS_RETRO_FRAME: &str = include_str!("../shaders/fs_retro_frame.glsl");
pub const FS_CRT_GLASS: &str = include_str!("../shaders/fs_crt_glass.glsl");
pub const FS_NIGHT_GLOW: &str = include_str!("../shaders/fs_night_glow.glsl");
pub const VS_POPUP: &str = include_str!("../shaders/vs_popup.glsl");
pub const FS_POPUP: &str = include_str!("../shaders/fs_popup.glsl");
pub const FS_BLIT: &str = include_str!("../shaders/fs_blit.glsl");
pub const VS_RETRO_MOUSE: &str = include_str!("../shaders/vs_retro_mouse.glsl");
pub const FS_RETRO_MOUSE: &str = include_str!("../shaders/fs_retro_mouse.glsl");
pub const FS_LINEARIZE: &str = include_str!("../shaders/fs_linearize.glsl");
pub const FS_CRT_BEAM: &str = include_str!("../shaders/fs_crt_beam.glsl");
pub const FS_CRT_BEAM_MASK: &str = include_str!("../shaders/fs_crt_beam_mask.glsl");

/// Paired GLSL vertex and fragment shader sources for program compilation.
#[derive(Clone, Copy, Debug)]
pub struct ShaderSourcePair {
    pub vertex: &'static str,
    pub fragment: &'static str,
}

unsafe fn compile_shader(gl: &glow::Context, shader_type: u32, source: &str) -> glow::Shader {
    let shader = gl.create_shader(shader_type).expect("Cannot create shader");
    gl.shader_source(shader, source);
    gl.compile_shader(shader);
    if !gl.get_shader_compile_status(shader) {
        panic!("{}", gl.get_shader_info_log(shader));
    }
    shader
}

pub unsafe fn compile_program(gl: &glow::Context, sources: ShaderSourcePair) -> glow::Program {
    let program = gl.create_program().expect("Cannot create program");
    let shaders = [
        compile_shader(gl, glow::VERTEX_SHADER, sources.vertex),
        compile_shader(gl, glow::FRAGMENT_SHADER, sources.fragment),
    ];

    for shader in shaders {
        gl.attach_shader(program, shader);
    }

    gl.link_program(program);
    if !gl.get_program_link_status(program) {
        panic!("{}", gl.get_program_info_log(program));
    }

    for shader in shaders {
        gl.detach_shader(program, shader);
        gl.delete_shader(shader);
    }

    program
}

/// Allocates a full-screen NDC quad VAO + VBO with interleaved `(pos.xy, uv.xy)` attributes.
pub(crate) unsafe fn create_fullscreen_quad(
    gl: &glow::Context,
) -> (glow::VertexArray, glow::Buffer) {
    let vao = gl
        .create_vertex_array()
        .expect("Cannot create vertex array");
    let vbo = gl.create_buffer().expect("Cannot create vertex buffer");
    let vertices: [f32; 16] = [
        -1.0, -1.0, 0.0, 0.0, 1.0, -1.0, 1.0, 0.0, -1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0,
    ];
    let stride = 4 * std::mem::size_of::<f32>() as i32;
    let uv_offset = 2 * std::mem::size_of::<f32>() as i32;

    gl.bind_vertex_array(Some(vao));
    gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
    gl.buffer_data_u8_slice(
        glow::ARRAY_BUFFER,
        bytemuck::cast_slice(&vertices),
        glow::STATIC_DRAW,
    );
    gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
    gl.enable_vertex_attrib_array(0);
    gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, stride, uv_offset);
    gl.enable_vertex_attrib_array(1);
    gl.bind_buffer(glow::ARRAY_BUFFER, None);
    gl.bind_vertex_array(None);
    (vao, vbo)
}

/// Configures 2D texture min/mag filter and edge clamping on the currently bound `TEXTURE_2D`.
pub(crate) unsafe fn configure_tex_2d_sampling(gl: &glow::Context, filter: u32) {
    let filter_i32 = filter as i32;
    let clamp = glow::CLAMP_TO_EDGE as i32;
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, filter_i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, filter_i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, clamp);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, clamp);
}

/// Attaches `tex` as `COLOR_ATTACHMENT0` of `fbo`.
pub(crate) unsafe fn bind_fbo_color_texture(
    gl: &glow::Context,
    fbo: glow::Framebuffer,
    tex: glow::Texture,
) {
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
    gl.framebuffer_texture_2d(
        glow::FRAMEBUFFER,
        glow::COLOR_ATTACHMENT0,
        glow::TEXTURE_2D,
        Some(tex),
        0,
    );
}
