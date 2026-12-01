//! AMD FidelityFX Optical Flow v5 + Motion-Compensated Frame Interpolation (GLSL 430 compute).
//!
//! Used exclusively on desktop Linux for PS5 Remote Play streams configured at 30 FPS
//! to synthesize smooth 60 FPS motion-compensated midpoint frames (`t = 0.5`) directly
//! inside the OpenGL rendering pipeline before upscaling and CRT filters.

use super::geometry::TexDims;
use super::programs::configure_tex_2d_sampling;
use eframe::glow::{self, HasContext};

const PYRAMID_LEVELS: usize = 7;
const FLOW_SEARCH_LEVELS: usize = 6; // Pyramid levels 0..=5 (1/1 to 1/32 resolution, covering +/-256px+ at 1080p).
const SCD_LEVEL: usize = 5; // 1/32 resolution for fast, noise-resistant SCD histograms.

pub const DEFAULT_FRAMEGEN_ARTIFACT_GUARD: f32 = 0.65;
pub const DEFAULT_FRAMEGEN_SCD_SENSITIVITY: f32 = 0.50;
pub const DEFAULT_FRAMEGEN_HUD_PROTECTION: f32 = 0.70;

const CS_PREPARE_LUMA: &str = include_str!("../shaders/cs_ffx_of_prepare_luma.glsl");
const CS_LUMA_PYRAMID: &str = include_str!("../shaders/cs_ffx_of_luma_pyramid.glsl");
const CS_SCD: &str = include_str!("../shaders/cs_ffx_of_scd.glsl");
const CS_SEARCH_V5: &str = include_str!("../shaders/cs_ffx_of_search_v5.glsl");
const CS_FILTER_SCALE_V5: &str = include_str!("../shaders/cs_ffx_of_filter_scale_v5.glsl");
const CS_REPROJECT_MID: &str = include_str!("../shaders/cs_ffx_of_reproject_mid.glsl");
const CS_HUD_MASK: &str = include_str!("../shaders/cs_ffx_hud_mask.glsl");
const CS_FRAME_INTERP: &str = include_str!("../shaders/cs_ffx_frame_interp.glsl");

/// User-tunable FidelityFX Frame Gen quality & artifact-control parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FfxFrameGenParams {
    /// Strictness of cycle-consistency validation & unmatchable-pixel fallback (`0.0..=1.0`).
    /// Higher values suppress warping/smearing glitches more aggressively.
    pub artifact_guard: f32,
    /// Scene Change Detection sensitivity (`0.0..=1.0`). Higher values fall back sooner on cuts/whips.
    pub scd_sensitivity: f32,
    /// 5-tap stationary-edge HUD/subtitle lock strength (`0.0..=1.0`).
    pub hud_protection: f32,
}

impl Default for FfxFrameGenParams {
    fn default() -> Self {
        Self {
            artifact_guard: DEFAULT_FRAMEGEN_ARTIFACT_GUARD,
            scd_sensitivity: DEFAULT_FRAMEGEN_SCD_SENSITIVITY,
            hud_protection: DEFAULT_FRAMEGEN_HUD_PROTECTION,
        }
    }
}

impl FfxFrameGenParams {
    pub fn sanitized(self) -> Self {
        let clamp_or = |v: f32, fallback: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                fallback
            }
        };
        Self {
            artifact_guard: clamp_or(self.artifact_guard, DEFAULT_FRAMEGEN_ARTIFACT_GUARD),
            scd_sensitivity: clamp_or(self.scd_sensitivity, DEFAULT_FRAMEGEN_SCD_SENSITIVITY),
            hud_protection: clamp_or(self.hud_protection, DEFAULT_FRAMEGEN_HUD_PROTECTION),
        }
    }

    pub fn cache_bits(self) -> [u32; 3] {
        let s = self.sanitized();
        [
            s.artifact_guard.to_bits(),
            s.scd_sensitivity.to_bits(),
            s.hud_protection.to_bits(),
        ]
    }
}

/// Per-paint request passed from the presentation pacer into `CrtFilterRenderer`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameGenPaintRequest {
    /// Keep GPU frame history rotating so `F(t-1)` and `F(t)` are both available.
    pub enabled: bool,
    /// When true, synthesize and present the midpoint frame `F(t - 0.5)`.
    /// When false, present the real frame `F(t)`.
    pub show_interpolated: bool,
    /// Live-adjustable optical flow & interpolation quality parameters.
    pub params: FfxFrameGenParams,
}

/// Per-frame interpolation inputs for `FfxFrameGen::interpolate`.
#[derive(Clone, Copy, Debug)]
pub struct FrameGenRequest {
    pub prev_tex: glow::Texture,
    pub curr_tex: glow::Texture,
    pub prev_captured_at: i64,
    pub curr_captured_at: i64,
    pub size: TexDims,
    pub show_interpolated: bool,
    pub params: FfxFrameGenParams,
}

/// Live execution telemetry for the Debug overlay (`D`) and GPU regression tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FfxFrameGenRunInfo {
    pub supported: bool,
    pub input_size: (u32, u32),
    pub generated_count: u64,
    pub scd_fallback_count: u64,
    pub last_scene_cut: bool,
    pub showing_interpolated: bool,
}

#[derive(Clone, Copy)]
enum WorkgroupSize {
    Dim8 = 8,
    Dim16 = 16,
}

#[derive(Clone, Copy)]
struct ComputeShaderSource {
    name: &'static str,
    src: &'static str,
}

#[derive(Clone, Copy)]
struct Tex2dSpec {
    internal_format: u32,
    size: TexDims,
    format: u32,
    ty: u32,
    filter: u32,
}

impl Tex2dSpec {
    const fn r8_linear(size: TexDims) -> Self {
        Self {
            internal_format: glow::R8,
            size,
            format: glow::RED,
            ty: glow::UNSIGNED_BYTE,
            filter: glow::LINEAR,
        }
    }

    const fn rgba8_linear(size: TexDims) -> Self {
        Self {
            internal_format: glow::RGBA8,
            size,
            format: glow::RGBA,
            ty: glow::UNSIGNED_BYTE,
            filter: glow::LINEAR,
        }
    }

    const fn rg16i_nearest(size: TexDims) -> Self {
        Self {
            internal_format: glow::RG16I,
            size,
            format: glow::RG_INTEGER,
            ty: glow::SHORT,
            filter: glow::NEAREST,
        }
    }

    const fn r32ui_nearest(size: TexDims) -> Self {
        Self {
            internal_format: glow::R32UI,
            size,
            format: glow::RED_INTEGER,
            ty: glow::UNSIGNED_INT,
            filter: glow::NEAREST,
        }
    }

    const fn rgba16f_linear(size: TexDims) -> Self {
        Self {
            internal_format: glow::RGBA16F,
            size,
            format: glow::RGBA,
            ty: glow::HALF_FLOAT,
            filter: glow::LINEAR,
        }
    }
}

#[derive(Clone, Copy)]
enum ImageAccess {
    WriteR8,
    WriteRg16i,
    WriteRgba8,
    WriteRgba16f,
    WriteR32ui,
    ReadWriteR32ui,
}

unsafe fn bind_image_2d(gl: &glow::Context, unit: u32, tex: glow::Texture, access: ImageAccess) {
    let (gl_access, gl_fmt) = match access {
        ImageAccess::WriteR8 => (glow::WRITE_ONLY, glow::R8),
        ImageAccess::WriteRg16i => (glow::WRITE_ONLY, glow::RG16I),
        ImageAccess::WriteRgba8 => (glow::WRITE_ONLY, glow::RGBA8),
        ImageAccess::WriteRgba16f => (glow::WRITE_ONLY, glow::RGBA16F),
        ImageAccess::WriteR32ui => (glow::WRITE_ONLY, glow::R32UI),
        ImageAccess::ReadWriteR32ui => (glow::READ_WRITE, glow::R32UI),
    };
    gl.bind_image_texture(unit, tex, 0, false, 0, gl_access, gl_fmt);
}

unsafe fn uniform_dims(gl: &glow::Context, loc: Option<&glow::UniformLocation>, size: TexDims) {
    gl.uniform_2_i32(loc, size.width as i32, size.height as i32);
}

unsafe fn dispatch_2d(gl: &glow::Context, size: TexDims, group: WorkgroupSize) {
    gl.dispatch_compute(
        dispatch_groups(size.width, group),
        dispatch_groups(size.height, group),
        1,
    );
}

#[derive(Clone, Copy)]
struct FlowSlotPair {
    src: usize,
    reference: usize,
}

#[derive(Clone, Copy)]
struct ScdDispatch {
    slots: FlowSlotPair,
    reset: bool,
    sensitivity: f32,
}

#[derive(Clone, Copy)]
struct CapturedTexture {
    tex: glow::Texture,
    captured_at: i64,
}

#[derive(Clone, Copy)]
struct FrameColorPair {
    prev: glow::Texture,
    curr: glow::Texture,
}

#[derive(Clone, Copy)]
enum RunStatus {
    Unsupported,
    Passthrough,
    Interpolated,
}

struct PyramidLayout {
    level_dims: [TexDims; PYRAMID_LEVELS],
    grid_dims: [TexDims; FLOW_SEARCH_LEVELS],
    coarsest_search_level: usize,
    scd_level: usize,
}

#[derive(Clone, Copy)]
struct ReprojectPassSpec {
    mode: i32,
    groups: (u32, u32),
    barrier: u32,
}

#[derive(Clone, Copy)]
struct FilterPassSpec {
    mode: i32,
    tex0: glow::Texture,
    tex1: Option<glow::Texture>,
    out_img: glow::Texture,
}

fn dispatch_groups(extent: u32, group: WorkgroupSize) -> u32 {
    extent.div_ceil(group as u32).max(1)
}

fn pyramid_dims(size: TexDims) -> [TexDims; PYRAMID_LEVELS] {
    let mut dims = [TexDims {
        width: 1,
        height: 1,
    }; PYRAMID_LEVELS];
    dims[0] = size.clamped();
    for i in 1..PYRAMID_LEVELS {
        dims[i] = TexDims {
            width: dims[i - 1].width.div_ceil(2).max(1),
            height: dims[i - 1].height.div_ceil(2).max(1),
        };
    }
    dims
}

fn flow_grid_dims(level_size: TexDims) -> TexDims {
    TexDims {
        width: dispatch_groups(level_size.width, WorkgroupSize::Dim8),
        height: dispatch_groups(level_size.height, WorkgroupSize::Dim8),
    }
}

fn compute_pyramid_layout(size: TexDims) -> PyramidLayout {
    let level_dims = pyramid_dims(size);
    let grid_dims = std::array::from_fn(|level| flow_grid_dims(level_dims[level]));
    let coarsest_search_level = (0..FLOW_SEARCH_LEVELS)
        .rfind(|&level| level_dims[level].width >= 8 && level_dims[level].height >= 8)
        .unwrap_or(0);
    // Choose SCD level near 1/32 resolution while keeping at least 16x12 pixels on small frames.
    let mut scd_level = SCD_LEVEL.min(PYRAMID_LEVELS - 1);
    while scd_level > 0 && (level_dims[scd_level].width < 16 || level_dims[scd_level].height < 12) {
        scd_level -= 1;
    }
    PyramidLayout {
        level_dims,
        grid_dims,
        coarsest_search_level,
        scd_level,
    }
}

unsafe fn gl_supports_compute_430(gl: &glow::Context) -> bool {
    let major = gl.get_parameter_i32(glow::MAJOR_VERSION);
    let minor = gl.get_parameter_i32(glow::MINOR_VERSION);
    major > 4 || (major == 4 && minor >= 3)
}

unsafe fn compile_compute_program(
    gl: &glow::Context,
    source: ComputeShaderSource,
) -> Result<glow::Program, String> {
    let shader = gl
        .create_shader(glow::COMPUTE_SHADER)
        .map_err(|e| format!("{}: create_shader failed: {e}", source.name))?;
    gl.shader_source(shader, source.src);
    gl.compile_shader(shader);
    if !gl.get_shader_compile_status(shader) {
        let log = gl.get_shader_info_log(shader);
        gl.delete_shader(shader);
        return Err(format!("{}: compile error:\n{log}", source.name));
    }

    let program = gl
        .create_program()
        .map_err(|e| format!("{}: create_program failed: {e}", source.name))?;
    gl.attach_shader(program, shader);
    gl.link_program(program);
    gl.detach_shader(program, shader);
    gl.delete_shader(shader);

    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(format!("{}: link error:\n{log}", source.name));
    }
    Ok(program)
}

unsafe fn alloc_tex_2d(gl: &glow::Context, tex: glow::Texture, spec: Tex2dSpec) {
    let clamped = spec.size.clamped();
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        spec.internal_format as i32,
        clamped.width as i32,
        clamped.height as i32,
        0,
        spec.format,
        spec.ty,
        None,
    );
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_BASE_LEVEL, 0);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAX_LEVEL, 0);
    configure_tex_2d_sampling(gl, spec.filter);
}

unsafe fn create_tex_array<const N: usize>(
    gl: &glow::Context,
) -> Result<[glow::Texture; N], String> {
    let mut created = Vec::with_capacity(N);
    for _ in 0..N {
        match gl.create_texture() {
            Ok(tex) => created.push(tex),
            Err(e) => {
                for tex in created {
                    gl.delete_texture(tex);
                }
                return Err(format!("create_texture: {e}"));
            }
        }
    }
    Ok(std::array::from_fn(|i| created[i]))
}

unsafe fn create_linear_sampler(gl: &glow::Context) -> Result<glow::Sampler, String> {
    let sampler = gl
        .create_sampler()
        .map_err(|e| format!("create_sampler: {e}"))?;
    gl.sampler_parameter_i32(sampler, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
    gl.sampler_parameter_i32(sampler, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.sampler_parameter_i32(sampler, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
    gl.sampler_parameter_i32(sampler, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
    Ok(sampler)
}

unsafe fn create_scd_ssbo(gl: &glow::Context) -> Result<glow::Buffer, String> {
    let ssbo = gl
        .create_buffer()
        .map_err(|e| format!("create_buffer(scd_ssbo): {e}"))?;
    let zero_stats = [0u32; 16];
    gl.bind_buffer(glow::SHADER_STORAGE_BUFFER, Some(ssbo));
    gl.buffer_data_u8_slice(
        glow::SHADER_STORAGE_BUFFER,
        bytemuck::cast_slice(&zero_stats),
        glow::DYNAMIC_READ,
    );
    gl.bind_buffer(glow::SHADER_STORAGE_BUFFER, None);
    Ok(ssbo)
}

struct SavedComputeGlState {
    prev_active_tex: u32,
    prev_draw_fbo: i32,
}

impl SavedComputeGlState {
    unsafe fn capture(gl: &glow::Context) -> Self {
        let prev_active_tex = gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32;
        let prev_draw_fbo = gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.memory_barrier(glow::FRAMEBUFFER_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);
        Self {
            prev_active_tex,
            prev_draw_fbo,
        }
    }

    unsafe fn restore(self, gl: &glow::Context) {
        for unit in (0..=7u32).rev() {
            gl.active_texture(glow::TEXTURE0 + unit);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        gl.active_texture(self.prev_active_tex);
        gl.use_program(None);
        let fbo = std::num::NonZero::new(self.prev_draw_fbo as u32)
            .map(|nz| glow::Framebuffer::from(glow::NativeFramebuffer(nz)));
        gl.bind_framebuffer(glow::FRAMEBUFFER, fbo);
    }
}

struct FrameGenPrograms {
    prepare_luma: glow::Program,
    pyramid: glow::Program,
    scd: glow::Program,
    search: glow::Program,
    filter_scale: glow::Program,
    reproject: glow::Program,
    hud_mask: glow::Program,
    interp: glow::Program,
}

const COMPUTE_SOURCES: [ComputeShaderSource; 8] = [
    ComputeShaderSource {
        name: "cs_ffx_of_prepare_luma",
        src: CS_PREPARE_LUMA,
    },
    ComputeShaderSource {
        name: "cs_ffx_of_luma_pyramid",
        src: CS_LUMA_PYRAMID,
    },
    ComputeShaderSource {
        name: "cs_ffx_of_scd",
        src: CS_SCD,
    },
    ComputeShaderSource {
        name: "cs_ffx_of_search_v5",
        src: CS_SEARCH_V5,
    },
    ComputeShaderSource {
        name: "cs_ffx_of_filter_scale_v5",
        src: CS_FILTER_SCALE_V5,
    },
    ComputeShaderSource {
        name: "cs_ffx_of_reproject_mid",
        src: CS_REPROJECT_MID,
    },
    ComputeShaderSource {
        name: "cs_ffx_hud_mask",
        src: CS_HUD_MASK,
    },
    ComputeShaderSource {
        name: "cs_ffx_frame_interp",
        src: CS_FRAME_INTERP,
    },
];

impl FrameGenPrograms {
    unsafe fn compile_all(gl: &glow::Context) -> Result<Self, String> {
        let mut compiled = Vec::with_capacity(COMPUTE_SOURCES.len());
        for source in COMPUTE_SOURCES {
            match compile_compute_program(gl, source) {
                Ok(prog) => compiled.push(prog),
                Err(err) => {
                    for prog in compiled {
                        gl.delete_program(prog);
                    }
                    return Err(err);
                }
            }
        }
        Ok(Self {
            prepare_luma: compiled[0],
            pyramid: compiled[1],
            scd: compiled[2],
            search: compiled[3],
            filter_scale: compiled[4],
            reproject: compiled[5],
            hud_mask: compiled[6],
            interp: compiled[7],
        })
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        for prog in [
            self.prepare_luma,
            self.pyramid,
            self.scd,
            self.search,
            self.filter_scale,
            self.reproject,
            self.hud_mask,
            self.interp,
        ] {
            gl.delete_program(prog);
        }
    }
}

struct FrameGenUniforms {
    prepare_luma_size: Option<glow::UniformLocation>,
    pyramid_src_size: Option<glow::UniformLocation>,
    pyramid_dst_size: Option<glow::UniformLocation>,
    scd_level_size: Option<glow::UniformLocation>,
    scd_reset: Option<glow::UniformLocation>,
    scd_sensitivity: Option<glow::UniformLocation>,
    search_level_size: Option<glow::UniformLocation>,
    search_grid_size: Option<glow::UniformLocation>,
    search_has_coarse: Option<glow::UniformLocation>,
    search_radius: Option<glow::UniformLocation>,
    filter_in_size: Option<glow::UniformLocation>,
    filter_out_size: Option<glow::UniformLocation>,
    filter_mode: Option<glow::UniformLocation>,
    reproject_grid_size: Option<glow::UniformLocation>,
    reproject_mode: Option<glow::UniformLocation>,
    reproject_consistency_thresh: Option<glow::UniformLocation>,
    reproject_artifact_guard: Option<glow::UniformLocation>,
    hud_mask_frame_size: Option<glow::UniformLocation>,
    hud_mask_grid_size: Option<glow::UniformLocation>,
    hud_mask_hud_protection: Option<glow::UniformLocation>,
    interp_frame_size: Option<glow::UniformLocation>,
    interp_grid_size: Option<glow::UniformLocation>,
    interp_artifact_guard: Option<glow::UniformLocation>,
    interp_hud_protection: Option<glow::UniformLocation>,
}

impl FrameGenUniforms {
    unsafe fn from_programs(gl: &glow::Context, p: &FrameGenPrograms) -> Self {
        Self {
            prepare_luma_size: gl.get_uniform_location(p.prepare_luma, "u_input_size"),
            pyramid_src_size: gl.get_uniform_location(p.pyramid, "u_src_size"),
            pyramid_dst_size: gl.get_uniform_location(p.pyramid, "u_dst_size"),
            scd_level_size: gl.get_uniform_location(p.scd, "u_level_size"),
            scd_reset: gl.get_uniform_location(p.scd, "u_reset"),
            scd_sensitivity: gl.get_uniform_location(p.scd, "u_scd_sensitivity"),
            search_level_size: gl.get_uniform_location(p.search, "u_level_size"),
            search_grid_size: gl.get_uniform_location(p.search, "u_grid_size"),
            search_has_coarse: gl.get_uniform_location(p.search, "u_has_coarse"),
            search_radius: gl.get_uniform_location(p.search, "u_search_radius"),
            filter_in_size: gl.get_uniform_location(p.filter_scale, "u_in_size"),
            filter_out_size: gl.get_uniform_location(p.filter_scale, "u_out_size"),
            filter_mode: gl.get_uniform_location(p.filter_scale, "u_mode"),
            reproject_grid_size: gl.get_uniform_location(p.reproject, "u_grid_size"),
            reproject_mode: gl.get_uniform_location(p.reproject, "u_mode"),
            reproject_consistency_thresh: gl
                .get_uniform_location(p.reproject, "u_consistency_thresh"),
            reproject_artifact_guard: gl.get_uniform_location(p.reproject, "u_artifact_guard"),
            hud_mask_frame_size: gl.get_uniform_location(p.hud_mask, "u_frame_size"),
            hud_mask_grid_size: gl.get_uniform_location(p.hud_mask, "u_grid_size"),
            hud_mask_hud_protection: gl.get_uniform_location(p.hud_mask, "u_hud_protection"),
            interp_frame_size: gl.get_uniform_location(p.interp, "u_frame_size"),
            interp_grid_size: gl.get_uniform_location(p.interp, "u_grid_size"),
            interp_artifact_guard: gl.get_uniform_location(p.interp, "u_artifact_guard"),
            interp_hud_protection: gl.get_uniform_location(p.interp, "u_hud_protection"),
        }
    }
}

struct FrameGenTextures {
    luma_pyramids: [[glow::Texture; PYRAMID_LEVELS]; 2],
    flow_raw: [glow::Texture; FLOW_SEARCH_LEVELS],
    flow_filt_coarse: [glow::Texture; FLOW_SEARCH_LEVELS],
    flow_up: [glow::Texture; FLOW_SEARCH_LEVELS],
    fwd_flow_l0: glow::Texture,
    bwd_flow_l0: glow::Texture,
    mid_flow_packed: glow::Texture,
    mid_flow: glow::Texture,
    mid_flow_med: glow::Texture,
    mid_flow_smooth: glow::Texture,
    mid_conf: glow::Texture,
    mid_aux_raw: glow::Texture,
    mid_aux_smooth: glow::Texture,
    hud_mask: glow::Texture,
    scd_tex: glow::Texture,
    interp_tex: glow::Texture,
}

impl FrameGenTextures {
    unsafe fn create_all(gl: &glow::Context) -> Result<Self, String> {
        let make_tex = || {
            gl.create_texture()
                .map_err(|e| format!("create_texture: {e}"))
        };
        let scd_tex = make_tex()?;
        let scd_size = TexDims {
            width: 3,
            height: 1,
        };
        alloc_tex_2d(gl, scd_tex, Tex2dSpec::r32ui_nearest(scd_size));
        gl.bind_texture(glow::TEXTURE_2D, None);

        Ok(Self {
            luma_pyramids: [create_tex_array(gl)?, create_tex_array(gl)?],
            flow_raw: create_tex_array(gl)?,
            flow_filt_coarse: create_tex_array(gl)?,
            flow_up: create_tex_array(gl)?,
            fwd_flow_l0: make_tex()?,
            bwd_flow_l0: make_tex()?,
            mid_flow_packed: make_tex()?,
            mid_flow: make_tex()?,
            mid_flow_med: make_tex()?,
            mid_flow_smooth: make_tex()?,
            mid_conf: make_tex()?,
            mid_aux_raw: make_tex()?,
            mid_aux_smooth: make_tex()?,
            hud_mask: make_tex()?,
            scd_tex,
            interp_tex: make_tex()?,
        })
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        for pyramid in &self.luma_pyramids {
            for &tex in pyramid {
                gl.delete_texture(tex);
            }
        }
        let grouped = self
            .flow_raw
            .iter()
            .chain(&self.flow_filt_coarse)
            .chain(&self.flow_up);
        for &tex in grouped {
            gl.delete_texture(tex);
        }
        for tex in [
            self.fwd_flow_l0,
            self.bwd_flow_l0,
            self.mid_flow_packed,
            self.mid_flow,
            self.mid_flow_med,
            self.mid_flow_smooth,
            self.mid_conf,
            self.mid_aux_raw,
            self.mid_aux_smooth,
            self.hud_mask,
            self.scd_tex,
            self.interp_tex,
        ] {
            gl.delete_texture(tex);
        }
    }
}

struct FfxFrameGenGpu {
    progs: FrameGenPrograms,
    u: FrameGenUniforms,
    tex: FrameGenTextures,
    luma_slot_key: [Option<(glow::Texture, i64)>; 2],
    next_luma_slot: usize,
    linear_sampler: glow::Sampler,
    scd_ssbo: glow::Buffer,
    scd_fence: Option<glow::Fence>,
    allocated_size: TexDims,
    level_dims: [TexDims; PYRAMID_LEVELS],
    grid_dims: [TexDims; FLOW_SEARCH_LEVELS],
    coarsest_search_level: usize,
    scd_level: usize,
}

impl FfxFrameGenGpu {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let progs = FrameGenPrograms::compile_all(gl)?;
        let u = FrameGenUniforms::from_programs(gl, &progs);
        let tex = FrameGenTextures::create_all(gl)?;
        let linear_sampler = create_linear_sampler(gl)?;
        let scd_ssbo = create_scd_ssbo(gl)?;

        Ok(Self {
            progs,
            u,
            tex,
            luma_slot_key: [None, None],
            next_luma_slot: 0,
            linear_sampler,
            scd_ssbo,
            scd_fence: None,
            allocated_size: TexDims::default(),
            level_dims: [TexDims {
                width: 1,
                height: 1,
            }; PYRAMID_LEVELS],
            grid_dims: [TexDims {
                width: 1,
                height: 1,
            }; FLOW_SEARCH_LEVELS],
            coarsest_search_level: 0,
            scd_level: 0,
        })
    }

    unsafe fn alloc_pyramid_textures(
        &self,
        gl: &glow::Context,
        level_dims: &[TexDims; PYRAMID_LEVELS],
    ) {
        for pyramid in &self.tex.luma_pyramids {
            for (&tex, &size) in pyramid.iter().zip(level_dims.iter()) {
                alloc_tex_2d(gl, tex, Tex2dSpec::r8_linear(size));
            }
        }
    }

    unsafe fn alloc_flow_pyramid_textures(
        &self,
        gl: &glow::Context,
        grid_dims: &[TexDims; FLOW_SEARCH_LEVELS],
    ) {
        for (level, &size) in grid_dims.iter().enumerate() {
            let spec = Tex2dSpec::rg16i_nearest(size);
            alloc_tex_2d(gl, self.tex.flow_raw[level], spec);
            alloc_tex_2d(gl, self.tex.flow_filt_coarse[level], spec);
            alloc_tex_2d(gl, self.tex.flow_up[level], spec);
        }
    }

    unsafe fn alloc_midpoint_and_output_textures(
        &self,
        gl: &glow::Context,
        size: TexDims,
        grid0: TexDims,
    ) {
        let rg16i_spec = Tex2dSpec::rg16i_nearest(grid0);
        for tex in [
            self.tex.fwd_flow_l0,
            self.tex.bwd_flow_l0,
            self.tex.mid_flow,
            self.tex.mid_flow_med,
            self.tex.mid_flow_smooth,
        ] {
            alloc_tex_2d(gl, tex, rg16i_spec);
        }
        alloc_tex_2d(
            gl,
            self.tex.mid_flow_packed,
            Tex2dSpec::r32ui_nearest(grid0),
        );
        alloc_tex_2d(gl, self.tex.mid_conf, Tex2dSpec::r8_linear(grid0));
        alloc_tex_2d(gl, self.tex.mid_aux_raw, Tex2dSpec::rgba8_linear(grid0));
        alloc_tex_2d(gl, self.tex.mid_aux_smooth, Tex2dSpec::rgba8_linear(grid0));
        alloc_tex_2d(gl, self.tex.hud_mask, Tex2dSpec::r8_linear(size));
        alloc_tex_2d(gl, self.tex.interp_tex, Tex2dSpec::rgba16f_linear(size));
    }

    unsafe fn ensure_targets(&mut self, gl: &glow::Context, size: TexDims) {
        if self.allocated_size == size {
            return;
        }
        let layout = compute_pyramid_layout(size);
        self.alloc_pyramid_textures(gl, &layout.level_dims);
        self.alloc_flow_pyramid_textures(gl, &layout.grid_dims);
        self.alloc_midpoint_and_output_textures(gl, size, layout.grid_dims[0]);
        gl.bind_texture(glow::TEXTURE_2D, None);

        self.allocated_size = size;
        self.level_dims = layout.level_dims;
        self.grid_dims = layout.grid_dims;
        self.coarsest_search_level = layout.coarsest_search_level;
        self.scd_level = layout.scd_level;
        self.luma_slot_key = [None, None];
    }

    unsafe fn dispatch_prepare_luma(
        &self,
        gl: &glow::Context,
        slot: usize,
        color_tex: glow::Texture,
    ) {
        let d0 = self.level_dims[0];
        gl.use_program(Some(self.progs.prepare_luma));
        uniform_dims(gl, self.u.prepare_luma_size.as_ref(), d0);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(color_tex));
        bind_image_2d(gl, 0, self.tex.luma_pyramids[slot][0], ImageAccess::WriteR8);
        dispatch_2d(gl, d0, WorkgroupSize::Dim16);
        gl.memory_barrier(glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);
    }

    unsafe fn build_luma_pyramid(
        &mut self,
        gl: &glow::Context,
        slot: usize,
        frame: CapturedTexture,
    ) {
        if self.luma_slot_key[slot] == Some((frame.tex, frame.captured_at)) {
            return;
        }
        self.dispatch_prepare_luma(gl, slot, frame.tex);

        gl.use_program(Some(self.progs.pyramid));
        for level in 1..PYRAMID_LEVELS {
            let src = self.level_dims[level - 1];
            let dst = self.level_dims[level];
            uniform_dims(gl, self.u.pyramid_src_size.as_ref(), src);
            uniform_dims(gl, self.u.pyramid_dst_size.as_ref(), dst);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(
                glow::TEXTURE_2D,
                Some(self.tex.luma_pyramids[slot][level - 1]),
            );
            bind_image_2d(
                gl,
                0,
                self.tex.luma_pyramids[slot][level],
                ImageAccess::WriteR8,
            );
            dispatch_2d(gl, dst, WorkgroupSize::Dim16);
            gl.memory_barrier(
                glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT,
            );
        }
        self.luma_slot_key[slot] = Some((frame.tex, frame.captured_at));
    }

    unsafe fn dispatch_flow_search(&self, gl: &glow::Context, slots: FlowSlotPair, level: usize) {
        let level_sz = self.level_dims[level];
        let grid_sz = self.grid_dims[level];
        let has_coarse = level < self.coarsest_search_level;
        let search_radius = if level == 0 {
            2
        } else if level == self.coarsest_search_level {
            8
        } else {
            4
        };
        gl.use_program(Some(self.progs.search));
        uniform_dims(gl, self.u.search_level_size.as_ref(), level_sz);
        uniform_dims(gl, self.u.search_grid_size.as_ref(), grid_sz);
        gl.uniform_1_i32(self.u.search_has_coarse.as_ref(), i32::from(has_coarse));
        gl.uniform_1_i32(self.u.search_radius.as_ref(), search_radius);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(
            glow::TEXTURE_2D,
            Some(self.tex.luma_pyramids[slots.src][level]),
        );
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(
            glow::TEXTURE_2D,
            Some(self.tex.luma_pyramids[slots.reference][level]),
        );
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(
            glow::TEXTURE_2D,
            has_coarse.then_some(self.tex.flow_up[level]),
        );
        bind_image_2d(gl, 0, self.tex.flow_raw[level], ImageAccess::WriteRg16i);
        dispatch_2d(gl, grid_sz, WorkgroupSize::Dim8);
        gl.memory_barrier(glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);
    }

    unsafe fn dispatch_flow_median_and_upscale(
        &self,
        gl: &glow::Context,
        level: usize,
        out_l0_tex: glow::Texture,
    ) {
        let grid_sz = self.grid_dims[level];
        let filt_target = if level == 0 {
            out_l0_tex
        } else {
            self.tex.flow_filt_coarse[level]
        };
        gl.use_program(Some(self.progs.filter_scale));
        uniform_dims(gl, self.u.filter_in_size.as_ref(), grid_sz);
        uniform_dims(gl, self.u.filter_out_size.as_ref(), grid_sz);
        gl.uniform_1_i32(self.u.filter_mode.as_ref(), 0);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex.flow_raw[level]));
        bind_image_2d(gl, 0, filt_target, ImageAccess::WriteRg16i);
        dispatch_2d(gl, grid_sz, WorkgroupSize::Dim8);
        gl.memory_barrier(glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);

        if level > 0 {
            self.dispatch_flow_upscale(gl, level, filt_target);
        }
    }

    unsafe fn dispatch_flow_upscale(
        &self,
        gl: &glow::Context,
        level: usize,
        filt_target: glow::Texture,
    ) {
        let curr_sz = self.grid_dims[level];
        let next_sz = self.grid_dims[level - 1];
        uniform_dims(gl, self.u.filter_in_size.as_ref(), curr_sz);
        uniform_dims(gl, self.u.filter_out_size.as_ref(), next_sz);
        gl.uniform_1_i32(self.u.filter_mode.as_ref(), 1);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(filt_target));
        bind_image_2d(gl, 0, self.tex.flow_up[level - 1], ImageAccess::WriteRg16i);
        dispatch_2d(gl, next_sz, WorkgroupSize::Dim8);
        gl.memory_barrier(glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);
    }

    unsafe fn run_optical_flow_direction(
        &self,
        gl: &glow::Context,
        slots: FlowSlotPair,
        out_l0_tex: glow::Texture,
    ) {
        for level in (0..=self.coarsest_search_level).rev() {
            self.dispatch_flow_search(gl, slots, level);
            self.dispatch_flow_median_and_upscale(gl, level, out_l0_tex);
        }
    }

    unsafe fn run_scd(&mut self, gl: &glow::Context, dispatch: ScdDispatch) {
        let scd_sz = self.level_dims[self.scd_level];
        gl.use_program(Some(self.progs.scd));
        uniform_dims(gl, self.u.scd_level_size.as_ref(), scd_sz);
        gl.uniform_1_i32(self.u.scd_reset.as_ref(), i32::from(dispatch.reset));
        gl.uniform_1_f32(self.u.scd_sensitivity.as_ref(), dispatch.sensitivity);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(
            glow::TEXTURE_2D,
            Some(self.tex.luma_pyramids[dispatch.slots.src][self.scd_level]),
        );
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(
            glow::TEXTURE_2D,
            Some(self.tex.luma_pyramids[dispatch.slots.reference][self.scd_level]),
        );
        bind_image_2d(gl, 0, self.tex.scd_tex, ImageAccess::WriteR32ui);
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, Some(self.scd_ssbo));
        gl.dispatch_compute(1, 1, 1);
        gl.memory_barrier(
            glow::SHADER_IMAGE_ACCESS_BARRIER_BIT
                | glow::TEXTURE_FETCH_BARRIER_BIT
                | glow::SHADER_STORAGE_BARRIER_BIT,
        );
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, None);
    }

    unsafe fn bind_reproject_stage(&self, gl: &glow::Context, grid0: TexDims, artifact_guard: f32) {
        let guard = artifact_guard.clamp(0.0, 1.0);
        let consistency_thresh = 4.5 + (1.4 - 4.5) * guard;
        gl.use_program(Some(self.progs.reproject));
        uniform_dims(gl, self.u.reproject_grid_size.as_ref(), grid0);
        gl.uniform_1_f32(
            self.u.reproject_consistency_thresh.as_ref(),
            consistency_thresh,
        );
        gl.uniform_1_f32(self.u.reproject_artifact_guard.as_ref(), guard);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex.fwd_flow_l0));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex.bwd_flow_l0));
        bind_image_2d(gl, 0, self.tex.mid_flow_packed, ImageAccess::ReadWriteR32ui);
        bind_image_2d(gl, 1, self.tex.mid_flow, ImageAccess::WriteRg16i);
        bind_image_2d(gl, 2, self.tex.mid_conf, ImageAccess::WriteR8);
        bind_image_2d(gl, 3, self.tex.scd_tex, ImageAccess::ReadWriteR32ui);
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, Some(self.scd_ssbo));
    }

    unsafe fn refresh_scd_fence(&mut self, gl: &glow::Context) {
        if let Some(old_fence) = self.scd_fence.take() {
            gl.delete_sync(old_fence);
        }
        self.scd_fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).ok();
    }

    unsafe fn dispatch_reproject_passes(&mut self, gl: &glow::Context, groups: (u32, u32)) {
        let img_ssbo = glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::SHADER_STORAGE_BARRIER_BIT;
        let all_barriers = img_ssbo | glow::TEXTURE_FETCH_BARRIER_BIT;
        let passes = [
            ReprojectPassSpec {
                mode: 0,
                groups,
                barrier: img_ssbo,
            },
            ReprojectPassSpec {
                mode: 4,
                groups: (1, 1),
                barrier: glow::SHADER_STORAGE_BARRIER_BIT,
            },
            ReprojectPassSpec {
                mode: 1,
                groups,
                barrier: img_ssbo,
            },
            ReprojectPassSpec {
                mode: 2,
                groups,
                barrier: all_barriers,
            },
            ReprojectPassSpec {
                mode: 3,
                groups: (1, 1),
                barrier: all_barriers,
            },
        ];
        for pass in passes {
            gl.uniform_1_i32(self.u.reproject_mode.as_ref(), pass.mode);
            gl.dispatch_compute(pass.groups.0, pass.groups.1, 1);
            gl.memory_barrier(pass.barrier);
        }
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, None);
        self.refresh_scd_fence(gl);
    }

    unsafe fn run_filter_pass_step(
        &self,
        gl: &glow::Context,
        step: FilterPassSpec,
        groups: (u32, u32),
    ) {
        gl.uniform_1_i32(self.u.filter_mode.as_ref(), step.mode);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(step.tex0));
        if let Some(tex1) = step.tex1 {
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex1));
        }
        bind_image_2d(gl, 0, step.out_img, ImageAccess::WriteRg16i);
        gl.dispatch_compute(groups.0, groups.1, 1);
        gl.memory_barrier(glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);
    }

    unsafe fn dispatch_midpoint_flow_filtering(
        &self,
        gl: &glow::Context,
        grid0: TexDims,
        groups: (u32, u32),
    ) {
        gl.use_program(Some(self.progs.filter_scale));
        uniform_dims(gl, self.u.filter_in_size.as_ref(), grid0);
        uniform_dims(gl, self.u.filter_out_size.as_ref(), grid0);
        let steps = [
            FilterPassSpec {
                mode: 0,
                tex0: self.tex.mid_flow,
                tex1: None,
                out_img: self.tex.mid_flow_med,
            },
            FilterPassSpec {
                mode: 4,
                tex0: self.tex.mid_flow_med,
                tex1: Some(self.tex.mid_conf),
                out_img: self.tex.mid_flow,
            },
            FilterPassSpec {
                mode: 2,
                tex0: self.tex.mid_flow,
                tex1: Some(self.tex.mid_conf),
                out_img: self.tex.mid_flow_smooth,
            },
        ];
        for step in steps {
            self.run_filter_pass_step(gl, step, groups);
        }
    }

    unsafe fn dispatch_aux_matte_build(&self, gl: &glow::Context, groups: (u32, u32)) {
        gl.use_program(Some(self.progs.reproject));
        gl.uniform_1_i32(self.u.reproject_mode.as_ref(), 5);
        for (unit, tex) in [
            (glow::TEXTURE0, self.tex.fwd_flow_l0),
            (glow::TEXTURE1, self.tex.bwd_flow_l0),
            (glow::TEXTURE2, self.tex.mid_flow_smooth),
            (glow::TEXTURE3, self.tex.mid_conf),
        ] {
            gl.active_texture(unit);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        }
        bind_image_2d(gl, 4, self.tex.mid_aux_raw, ImageAccess::WriteRgba8);
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, Some(self.scd_ssbo));
        gl.dispatch_compute(groups.0, groups.1, 1);
        gl.memory_barrier(glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, None);
    }

    unsafe fn dispatch_aux_matte_blur(
        &self,
        gl: &glow::Context,
        grid0: TexDims,
        groups: (u32, u32),
    ) {
        gl.use_program(Some(self.progs.filter_scale));
        uniform_dims(gl, self.u.filter_in_size.as_ref(), grid0);
        uniform_dims(gl, self.u.filter_out_size.as_ref(), grid0);
        gl.uniform_1_i32(self.u.filter_mode.as_ref(), 3);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex.mid_aux_raw));
        bind_image_2d(gl, 1, self.tex.mid_aux_smooth, ImageAccess::WriteRgba8);
        gl.dispatch_compute(groups.0, groups.1, 1);
        gl.memory_barrier(glow::SHADER_IMAGE_ACCESS_BARRIER_BIT | glow::TEXTURE_FETCH_BARRIER_BIT);
    }

    unsafe fn run_midpoint_reprojection(&mut self, gl: &glow::Context, artifact_guard: f32) {
        let grid0 = self.grid_dims[0];
        let groups = (
            dispatch_groups(grid0.width, WorkgroupSize::Dim8),
            dispatch_groups(grid0.height, WorkgroupSize::Dim8),
        );
        self.bind_reproject_stage(gl, grid0, artifact_guard);
        self.dispatch_reproject_passes(gl, groups);
        self.dispatch_midpoint_flow_filtering(gl, grid0, groups);
        self.dispatch_aux_matte_build(gl, groups);
        self.dispatch_aux_matte_blur(gl, grid0, groups);
    }

    unsafe fn run_hud_mask(&self, gl: &glow::Context, slots: FlowSlotPair, hud_protection: f32) {
        let sz = self.allocated_size;
        gl.use_program(Some(self.progs.hud_mask));
        uniform_dims(gl, self.u.hud_mask_frame_size.as_ref(), sz);
        uniform_dims(gl, self.u.hud_mask_grid_size.as_ref(), self.grid_dims[0]);
        gl.uniform_1_f32(self.u.hud_mask_hud_protection.as_ref(), hud_protection);

        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex.luma_pyramids[slots.src][0]));
        gl.bind_sampler(0, Some(self.linear_sampler));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(
            glow::TEXTURE_2D,
            Some(self.tex.luma_pyramids[slots.reference][0]),
        );
        gl.bind_sampler(1, Some(self.linear_sampler));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex.mid_flow_smooth));
        gl.active_texture(glow::TEXTURE3);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex.scd_tex));
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, Some(self.scd_ssbo));

        bind_image_2d(gl, 0, self.tex.hud_mask, ImageAccess::WriteR8);
        dispatch_2d(gl, sz, WorkgroupSize::Dim16);
        gl.memory_barrier(glow::TEXTURE_FETCH_BARRIER_BIT | glow::SHADER_IMAGE_ACCESS_BARRIER_BIT);
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, None);
        gl.bind_sampler(0, None);
        gl.bind_sampler(1, None);
    }

    unsafe fn bind_interp_textures(&self, gl: &glow::Context, colors: FrameColorPair) {
        let bindings = [
            (0, colors.prev, true),
            (1, colors.curr, true),
            (2, self.tex.fwd_flow_l0, false),
            (3, self.tex.bwd_flow_l0, false),
            (4, self.tex.mid_flow_smooth, false),
            (5, self.tex.scd_tex, false),
            (6, self.tex.mid_aux_smooth, true),
            (7, self.tex.hud_mask, true),
        ];
        for (unit, tex, linear) in bindings {
            gl.active_texture(glow::TEXTURE0 + unit);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            if linear {
                gl.bind_sampler(unit, Some(self.linear_sampler));
            }
        }
    }

    unsafe fn run_frame_interp(
        &self,
        gl: &glow::Context,
        colors: FrameColorPair,
        params: FfxFrameGenParams,
    ) {
        let sz = self.allocated_size;
        gl.use_program(Some(self.progs.interp));
        uniform_dims(gl, self.u.interp_frame_size.as_ref(), sz);
        uniform_dims(gl, self.u.interp_grid_size.as_ref(), self.grid_dims[0]);
        gl.uniform_1_f32(self.u.interp_artifact_guard.as_ref(), params.artifact_guard);
        gl.uniform_1_f32(self.u.interp_hud_protection.as_ref(), params.hud_protection);
        self.bind_interp_textures(gl, colors);
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, Some(self.scd_ssbo));
        bind_image_2d(gl, 0, self.tex.interp_tex, ImageAccess::WriteRgba16f);
        dispatch_2d(gl, sz, WorkgroupSize::Dim16);
        gl.memory_barrier(glow::TEXTURE_FETCH_BARRIER_BIT | glow::SHADER_IMAGE_ACCESS_BARRIER_BIT);
        gl.bind_buffer_base(glow::SHADER_STORAGE_BUFFER, 0, None);
        for unit in [7, 6, 0, 1] {
            gl.bind_sampler(unit, None);
        }
    }

    unsafe fn poll_scd_telemetry(
        &mut self,
        gl: &glow::Context,
        blocking: bool,
    ) -> Option<[u32; 16]> {
        let fence = self.scd_fence?;
        let status = if blocking {
            gl.client_wait_sync(fence, glow::SYNC_FLUSH_COMMANDS_BIT, 1_000_000_000)
        } else {
            gl.client_wait_sync(fence, 0, 0)
        };
        if status != glow::ALREADY_SIGNALED && status != glow::CONDITION_SATISFIED {
            if status == glow::WAIT_FAILED {
                self.scd_fence = None;
                gl.delete_sync(fence);
            }
            return None;
        }
        self.scd_fence = None;
        gl.delete_sync(fence);

        let mut data = [0u32; 16];
        gl.bind_buffer(glow::SHADER_STORAGE_BUFFER, Some(self.scd_ssbo));
        gl.get_buffer_sub_data(
            glow::SHADER_STORAGE_BUFFER,
            0,
            bytemuck::cast_slice_mut(&mut data),
        );
        gl.bind_buffer(glow::SHADER_STORAGE_BUFFER, None);
        Some(data)
    }

    fn select_luma_slots(&mut self, prev: CapturedTexture) -> FlowSlotPair {
        let key = Some((prev.tex, prev.captured_at));
        let prev_slot = if self.luma_slot_key[0] == key {
            0
        } else if self.luma_slot_key[1] == key {
            1
        } else {
            self.next_luma_slot
        };
        let curr_slot = 1 - prev_slot;
        self.next_luma_slot = prev_slot;
        FlowSlotPair {
            src: prev_slot,
            reference: curr_slot,
        }
    }

    unsafe fn run_full_pipeline(
        &mut self,
        gl: &glow::Context,
        req: &FrameGenRequest,
        reset_scd: bool,
    ) -> glow::Texture {
        let saved = SavedComputeGlState::capture(gl);
        self.ensure_targets(gl, req.size);

        let prev = CapturedTexture {
            tex: req.prev_tex,
            captured_at: req.prev_captured_at,
        };
        let curr = CapturedTexture {
            tex: req.curr_tex,
            captured_at: req.curr_captured_at,
        };
        let slots = self.select_luma_slots(prev);
        self.build_luma_pyramid(gl, slots.src, prev);
        self.build_luma_pyramid(gl, slots.reference, curr);
        self.run_scd(
            gl,
            ScdDispatch {
                slots,
                reset: reset_scd,
                sensitivity: req.params.scd_sensitivity,
            },
        );
        self.run_flow_and_interp(gl, slots, req);
        saved.restore(gl);
        self.tex.interp_tex
    }

    unsafe fn run_flow_and_interp(
        &mut self,
        gl: &glow::Context,
        slots: FlowSlotPair,
        req: &FrameGenRequest,
    ) {
        let reverse_slots = FlowSlotPair {
            src: slots.reference,
            reference: slots.src,
        };
        self.run_optical_flow_direction(gl, slots, self.tex.fwd_flow_l0);
        self.run_optical_flow_direction(gl, reverse_slots, self.tex.bwd_flow_l0);
        self.run_midpoint_reprojection(gl, req.params.artifact_guard);
        self.run_hud_mask(gl, slots, req.params.hud_protection);
        self.run_frame_interp(
            gl,
            FrameColorPair {
                prev: req.prev_tex,
                curr: req.curr_tex,
            },
            req.params,
        );
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        if let Some(fence) = self.scd_fence {
            gl.delete_sync(fence);
        }
        self.progs.destroy(gl);
        self.tex.destroy(gl);
        gl.delete_sampler(self.linear_sampler);
        gl.delete_buffer(self.scd_ssbo);
    }
}

/// GPU manager for AMD FidelityFX Optical Flow v5 + midpoint frame interpolation.
pub struct FfxFrameGen {
    gpu: Option<FfxFrameGenGpu>,
    init_attempted: bool,
    init_error: Option<String>,
    last_pair: Option<(i64, i64, u32, u32, [u32; 3])>,
    generated_count: u64,
    scd_fallback_count: u64,
    last_scene_cut: bool,
    last_run: Option<FfxFrameGenRunInfo>,
}

// SAFETY: `FfxFrameGen` holds opaque GL handles (including `glow::Fence`) that are only
// accessed on the main thread while the owning OpenGL context is current (`paint`,
// `draw_passthrough`, and `destroy`).
unsafe impl Send for FfxFrameGen {}

impl FfxFrameGen {
    pub fn new(_gl: &glow::Context) -> Self {
        Self {
            gpu: None,
            init_attempted: false,
            init_error: None,
            last_pair: None,
            generated_count: 0,
            scd_fallback_count: 0,
            last_scene_cut: false,
            last_run: None,
        }
    }

    pub fn last_run(&self) -> Option<FfxFrameGenRunInfo> {
        self.last_run
    }

    pub fn init_error(&self) -> Option<&str> {
        self.init_error.as_deref()
    }

    pub fn reset_history(&mut self) {
        self.last_pair = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.luma_slot_key = [None, None];
        }
    }

    unsafe fn ensure_initialized(&mut self, gl: &glow::Context) {
        if self.init_attempted {
            return;
        }
        self.init_attempted = true;
        if !gl_supports_compute_430(gl) {
            let major = gl.get_parameter_i32(glow::MAJOR_VERSION);
            let minor = gl.get_parameter_i32(glow::MINOR_VERSION);
            let msg = format!("OpenGL {major}.{minor} does not support GL 4.3+ compute shaders");
            tracing::warn!("AMD FidelityFX Frame Gen disabled: {msg}");
            self.init_error = Some(msg);
            return;
        }
        match FfxFrameGenGpu::new(gl) {
            Ok(gpu) => self.gpu = Some(gpu),
            Err(err) => {
                tracing::error!("AMD FidelityFX Frame Gen compute init failed: {err}");
                self.init_error = Some(err);
            }
        }
    }

    fn record_run(&mut self, size: TexDims, status: RunStatus) {
        let supported = !matches!(status, RunStatus::Unsupported);
        self.last_run = Some(FfxFrameGenRunInfo {
            supported,
            input_size: size.as_tuple(),
            generated_count: self.generated_count,
            scd_fallback_count: self.scd_fallback_count,
            last_scene_cut: supported && self.last_scene_cut,
            showing_interpolated: matches!(status, RunStatus::Interpolated),
        });
    }

    unsafe fn poll_nonblocking_scd(&mut self, gl: &glow::Context) {
        if let Some(stats) = self
            .gpu
            .as_mut()
            .and_then(|gpu| gpu.poll_scd_telemetry(gl, false))
        {
            self.last_scene_cut = stats[0] != 0;
            self.scd_fallback_count = stats[3] as u64;
        }
    }

    fn pair_cache_key(req: &FrameGenRequest) -> (i64, i64, u32, u32, [u32; 3]) {
        (
            req.prev_captured_at,
            req.curr_captured_at,
            req.size.width,
            req.size.height,
            req.params.cache_bits(),
        )
    }

    /// Synthesizes (or returns cached) midpoint frame `F(t - 0.5)` between linear-RGB
    /// `prev_tex` and `curr_tex`. Falls back cleanly to `curr_tex` if OpenGL 4.3 compute
    /// shaders are unavailable.
    pub unsafe fn interpolate(
        &mut self,
        gl: &glow::Context,
        mut req: FrameGenRequest,
    ) -> glow::Texture {
        if req.size.width == 0 || req.size.height == 0 {
            return req.curr_tex;
        }
        req.params = req.params.sanitized();
        self.ensure_initialized(gl);
        if self.gpu.is_none() {
            self.record_run(req.size, RunStatus::Unsupported);
            return req.curr_tex;
        }
        self.poll_nonblocking_scd(gl);
        if !req.show_interpolated {
            self.record_run(req.size, RunStatus::Passthrough);
            return req.curr_tex;
        }

        let pair_key = Self::pair_cache_key(&req);
        let gpu = self.gpu.as_mut().unwrap();
        if self.last_pair == Some(pair_key) && gpu.allocated_size == req.size {
            let out_tex = gpu.tex.interp_tex;
            self.record_run(req.size, RunStatus::Interpolated);
            return out_tex;
        }
        let reset_scd = gpu.allocated_size != req.size || self.last_pair.is_none();
        let out_tex = gpu.run_full_pipeline(gl, &req, reset_scd);
        self.last_pair = Some(pair_key);
        self.generated_count = self.generated_count.saturating_add(1);
        self.record_run(req.size, RunStatus::Interpolated);
        out_tex
    }

    /// Synchronously drains the most recent SCD telemetry SSBO (used in GPU tests).
    #[cfg(test)]
    pub unsafe fn flush_scd_telemetry_sync(&mut self, gl: &glow::Context) {
        let Some(stats) = self
            .gpu
            .as_mut()
            .and_then(|gpu| gpu.poll_scd_telemetry(gl, true))
        else {
            return;
        };
        self.last_scene_cut = stats[0] != 0;
        self.scd_fallback_count = stats[3] as u64;
        if let Some(ref mut run) = self.last_run {
            run.last_scene_cut = self.last_scene_cut;
            run.scd_fallback_count = self.scd_fallback_count;
        }
    }

    pub unsafe fn destroy(&self, gl: &glow::Context) {
        if let Some(ref gpu) = self.gpu {
            gpu.destroy(gl);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pyramid_dimensions_round_up_cleanly_for_1080p_and_small_frames() {
        let p1080 = pyramid_dims(TexDims::from((1920, 1080)));
        assert_eq!(p1080[0].as_tuple(), (1920, 1080));
        assert_eq!(p1080[1].as_tuple(), (960, 540));
        assert_eq!(p1080[2].as_tuple(), (480, 270));
        assert_eq!(p1080[3].as_tuple(), (240, 135));
        assert_eq!(p1080[4].as_tuple(), (120, 68));
        assert_eq!(p1080[5].as_tuple(), (60, 34));
        assert_eq!(p1080[6].as_tuple(), (30, 17));
        assert_eq!(
            flow_grid_dims(TexDims::from((1920, 1080))).as_tuple(),
            (240, 135)
        );

        let tiny = pyramid_dims(TexDims::from((16, 16)));
        assert_eq!(tiny[0].as_tuple(), (16, 16));
        assert_eq!(tiny[4].as_tuple(), (1, 1));
        assert_eq!(tiny[6].as_tuple(), (1, 1));
    }

    #[test]
    fn framegen_params_sanitize_nans_and_out_of_range_values() {
        let dirty = FfxFrameGenParams {
            artifact_guard: f32::NAN,
            scd_sensitivity: 2.5,
            hud_protection: -0.4,
        };
        let clean = dirty.sanitized();
        assert_eq!(clean.artifact_guard, DEFAULT_FRAMEGEN_ARTIFACT_GUARD);
        assert_eq!(clean.scd_sensitivity, 1.0);
        assert_eq!(clean.hud_protection, 0.0);
    }
}
