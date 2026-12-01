use super::anime4k::{Anime4kUpscaleRequest, Anime4kUpscaler, Anime4kVariant};
use super::beam::{BeamPaintTarget, BeamRenderer};
use super::fft_filter::{FftApplyRequest, FftFilter};
use super::framegen::{FfxFrameGen, FfxFrameGenRunInfo, FrameGenPaintRequest, FrameGenRequest};
use super::fsr1::{Fsr1RunInfo, Fsr1UpscaleRequest, Fsr1Upscaler};
use super::geometry::{BeamProjectionConfig, OcrProjection, RenderedArea, TexDims};
use super::halo::{HaloPaintTarget, HaloRenderer};
use super::params::{
    AudioReactiveShaderParams, BeamShaderParams, CathodeInterferenceShaderParams,
    GlassShaderParams, HaloShaderParams, ShaderParams,
};
use super::programs::{
    bind_fbo_color_texture, compile_program, configure_tex_2d_sampling, create_fullscreen_quad,
    ShaderSourcePair, FS_AUDIO_REACTIVE, FS_BLIT, FS_CATHODE_INTERFERENCE, FS_CRT_GLASS,
    FS_DEINTERLACE, FS_FINAL, FS_LINEARIZE, FS_MEDIAN_3X1, FS_NIGHT_GLOW, FS_PASSTHROUGH,
    FS_PIXELATE, FS_POPUP, FS_RETRO_FRAME, FS_RETRO_MOUSE, FS_YUV_PLANAR, FS_YUYV_PACKED, VS_POPUP,
    VS_RETRO_MOUSE, VS_SRC,
};
use crate::video::types::{ColorRange, RawFrame, ScalerFilter};
use eframe::egui;
use eframe::glow::{self, HasContext};
use ffmpeg_next::format::Pixel;
use std::cell::Cell;
use std::num::NonZero;
use std::sync::{Arc, Mutex};

pub const RETRO_CURSOR_WIDTH: u32 = 16;
pub const RETRO_CURSOR_HEIGHT: u32 = 24;

const PASS_HIST_1: usize = 0;
const PASS_DEINTERLACE: usize = 1;
const PASS_HIST_2: usize = 2;
const PASS_PIXELATE: usize = 3;
const PASS_MEDIAN: usize = 4;
const PASS_INPUT: usize = 5;
const NUM_INTERMEDIATE_PASSES: usize = 6;
const HISTORY_SLOTS: [usize; 3] = [PASS_INPUT, PASS_HIST_1, PASS_HIST_2];

const RETRO_CURSOR_SPRITE: [&str; 24] = [
    "B...............",
    "BB..............",
    "BWB.............",
    "BWWBS...........",
    "BWWWWBS.........",
    "BWWWWWBS........",
    "BWWWWWWBS.......",
    "BWWWWWWWBS......",
    "BWWWWWWWWBS.....",
    "BWWWWWWWWWBS....",
    "BWWWWWWWWWWBS...",
    "BWWWWWWWWWWWBS..",
    "BWWWWWWBBBBBSS..",
    "BWWWBWWBS.......",
    "BWWB.BWWB.......",
    "BWB..BWWB.......",
    "BB....BWWB......",
    "B.....BWWB......",
    ".......BWWB.....",
    ".......BWWB.....",
    "........BB......",
    "................",
    "................",
    "................",
];

fn retro_cursor_pixel(ch: char) -> [u8; 4] {
    match ch {
        'B' => [0, 0, 0, 255],
        'W' => [255, 255, 255, 255],
        'S' => [0, 0, 0, 75],
        _ => [0, 0, 0, 0],
    }
}

fn generate_retro_cursor_pixels() -> [u8; (RETRO_CURSOR_WIDTH * RETRO_CURSOR_HEIGHT * 4) as usize] {
    let mut pixels = [0u8; (RETRO_CURSOR_WIDTH * RETRO_CURSOR_HEIGHT * 4) as usize];
    let width = RETRO_CURSOR_WIDTH as usize;
    let height = RETRO_CURSOR_HEIGHT as usize;
    RETRO_CURSOR_SPRITE
        .iter()
        .take(height)
        .enumerate()
        .for_each(|(y, row)| {
            row.chars().take(width).enumerate().for_each(|(x, ch)| {
                let idx = (y * width + x) * 4;
                pixels[idx..idx + 4].copy_from_slice(&retro_cursor_pixel(ch));
            });
        });
    pixels
}

/// Active primary shader stages and overlay options for `CrtFilterRenderer::paint`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PaintPipelineFlags {
    pub run_pixelate: bool,
    pub run_lottes: bool,
    pub run_halo: bool,
    pub run_beam: bool,
    pub skip_popup: bool,
}

/// Optional FFT frequency filter and thresholds for input preprocessing.
#[derive(Clone, Default)]
pub struct FftFilterRequest {
    pub filter: Option<Arc<Mutex<FftFilter>>>,
    pub mask_threshold: f32,
    pub black_threshold: f32,
}

/// Optional software retro cursor position and scissor clip rectangle.
#[derive(Clone, Copy, Debug, Default)]
pub struct SoftwareMouseOverlay {
    pub pos: Option<(f32, f32)>,
    pub clip: Option<[i32; 4]>,
}

/// Optional post-processing shader parameter blocks.
#[derive(Clone, Default)]
pub struct PostEffectsInput {
    pub cathode: Option<CathodeInterferenceShaderParams>,
    pub audio_reactive: Option<AudioReactiveShaderParams>,
    pub glass: Option<GlassShaderParams>,
}

/// Overscan, underscan, brightness, and gamma input adjustments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScanColorAdjustments {
    pub overscan_x: f32,
    pub overscan_y: f32,
    pub underscan_x: f32,
    pub underscan_y: f32,
    pub brightness: f32,
    pub gamma: f32,
}

impl Default for ScanColorAdjustments {
    fn default() -> Self {
        Self {
            overscan_x: 0.0,
            overscan_y: 0.0,
            underscan_x: 0.0,
            underscan_y: 0.0,
            brightness: 1.0,
            gamma: 1.0,
        }
    }
}

impl ScanColorAdjustments {
    fn from_shader_params(params: &ShaderParams) -> Self {
        Self {
            overscan_x: params.overscan_x,
            overscan_y: params.overscan_y,
            underscan_x: params.underscan_x,
            underscan_y: params.underscan_y,
            brightness: params.brightness,
            gamma: params.gamma,
        }
    }

    fn cache_bits(self) -> [u32; 6] {
        [
            self.overscan_x.to_bits(),
            self.overscan_y.to_bits(),
            self.underscan_x.to_bits(),
            self.underscan_y.to_bits(),
            self.brightness.to_bits(),
            self.gamma.to_bits(),
        ]
    }
}

/// Deinterlace pass configuration.
#[derive(Clone, Copy, Debug)]
pub struct DeinterlaceSettings {
    pub enabled: bool,
    pub mode: u8,
    pub blend: f32,
    pub motion_threshold: f32,
    pub line_spacing: f32,
    pub spatial_mix: f32,
}

impl Default for DeinterlaceSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: 0,
            blend: 0.0,
            motion_threshold: 0.0,
            line_spacing: 1.0,
            spatial_mix: 0.0,
        }
    }
}

impl DeinterlaceSettings {
    fn from_shader_params(params: &ShaderParams) -> Self {
        Self {
            enabled: params.deinterlace_filter_enabled,
            mode: params.deinterlace_mode,
            blend: params.deinterlace_blend,
            motion_threshold: params.deinterlace_motion_threshold,
            line_spacing: params.deinterlace_line_spacing,
            spatial_mix: params.deinterlace_spatial_mix,
        }
    }

    fn cache_bits(self) -> [u32; 4] {
        [
            self.blend.to_bits(),
            self.motion_threshold.to_bits(),
            self.line_spacing.to_bits(),
            self.spatial_mix.to_bits(),
        ]
    }
}

/// 3x1 median filter configuration.
#[derive(Clone, Copy, Debug, Default)]
pub struct MedianSettings {
    pub enabled: bool,
    pub mix: f32,
}

impl MedianSettings {
    fn from_shader_params(params: &ShaderParams) -> Self {
        Self {
            enabled: params.median_filter_enabled,
            mix: params.median_mix,
        }
    }
}

/// Per-frame request for `CrtFilterRenderer::paint`.
pub struct PaintFrameRequest {
    pub widget_rect: egui::Rect,
    pub fallback_texture: Option<glow::Texture>,
    pub resolution: (u32, u32),
    pub output_size: (f32, f32),
    pub params: ShaderParams,
    pub halo_params: HaloShaderParams,
    pub beam_params: BeamShaderParams,
    pub cathode_params: CathodeInterferenceShaderParams,
    pub audio_reactive_params: Option<AudioReactiveShaderParams>,
    pub glass_params: Option<GlassShaderParams>,
    pub time: f32,
    pub flags: PaintPipelineFlags,
    pub fft: FftFilterRequest,
    pub mouse: SoftwareMouseOverlay,
}

/// Per-frame request for `CrtFilterRenderer::draw_passthrough`.
pub struct PassthroughDrawRequest {
    pub widget_rect: egui::Rect,
    pub fallback_texture: Option<glow::Texture>,
    pub resolution: (u32, u32),
    pub output_size: (f32, f32),
    pub background_color: [f32; 3],
    pub horizontal_stretch: f32,
    pub vibrance: f32,
    pub scaler_filter: u8,
    pub fsr1_sharpness: f32,
    pub border_crop: [f32; 4],
    pub scan_color: ScanColorAdjustments,
    pub deinterlace: DeinterlaceSettings,
    pub median: MedianSettings,
    pub fft: FftFilterRequest,
    pub post_effects: PostEffectsInput,
    pub time: f32,
    pub mouse: SoftwareMouseOverlay,
    pub skip_popup: bool,
}

/// Per-frame parameters for `CrtFilterRenderer::draw_retro_frame`.
#[derive(Clone, Copy, Debug)]
pub struct RetroFrameRequest {
    pub resolution: (u32, u32),
    pub output_size: (f32, f32),
    pub horizontal_stretch: f32,
    pub border_crop: [f32; 4],
    pub warp: [f32; 2],
    pub corner_size: f32,
    pub filter_type: i32,
    pub time: f32,
    pub ambient_glow: f32,
    pub dark_mode: bool,
}

/// Per-frame parameters for `CrtFilterRenderer::draw_night_mode_glow`.
#[derive(Clone, Copy, Debug)]
pub struct NightGlowRequest {
    pub resolution: (u32, u32),
    pub output_size: (f32, f32),
    pub horizontal_stretch: f32,
    pub border_crop: [f32; 4],
    pub warp: [f32; 2],
    pub corner_size: f32,
    pub filter_type: i32,
    pub glow_intensity: f32,
}

unsafe fn set_sampler_uniform(gl: &glow::Context, prog: glow::Program, name: &str, unit: i32) {
    if let Some(loc) = gl.get_uniform_location(prog, name) {
        gl.uniform_1_i32(Some(&loc), unit);
    }
}

unsafe fn upload_embedded_rgba_texture(
    gl: &glow::Context,
    bytes: &[u8],
    wrap_mode: u32,
) -> glow::Texture {
    let mut img = image::load_from_memory(bytes)
        .expect("Failed to load embedded texture")
        .to_rgba8();
    image::imageops::flip_vertical_in_place(&mut img);
    let (w, h) = (img.width(), img.height());
    let texture = gl.create_texture().unwrap();
    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RGBA as i32,
        w as i32,
        h as i32,
        0,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        Some(&img.into_raw()),
    );
    gl.generate_mipmap(glow::TEXTURE_2D);
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MIN_FILTER,
        glow::LINEAR_MIPMAP_LINEAR as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MAG_FILTER,
        glow::LINEAR as i32,
    );
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, wrap_mode as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, wrap_mode as i32);
    gl.bind_texture(glow::TEXTURE_2D, None);
    texture
}

struct YuvProgram {
    prog: glow::Program,
    range: glow::UniformLocation,
    overscan: glow::UniformLocation,
    underscan: glow::UniformLocation,
    brightness: glow::UniformLocation,
    gamma: glow::UniformLocation,
}

impl YuvProgram {
    unsafe fn compile_planar(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_YUV_PLANAR,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "y_tex", 0);
        set_sampler_uniform(gl, prog, "u_tex", 1);
        set_sampler_uniform(gl, prog, "v_tex", 2);
        let built = Self::from_program(gl, prog);
        gl.use_program(None);
        built
    }

    unsafe fn compile_yuyv(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_YUYV_PACKED,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "raw_tex", 0);
        let built = Self::from_program(gl, prog);
        gl.use_program(None);
        built
    }

    unsafe fn from_program(gl: &glow::Context, prog: glow::Program) -> Self {
        Self {
            prog,
            range: gl.get_uniform_location(prog, "input_range").unwrap(),
            overscan: gl.get_uniform_location(prog, "overscan_offset").unwrap(),
            underscan: gl.get_uniform_location(prog, "underscan_stretch").unwrap(),
            brightness: gl.get_uniform_location(prog, "brightness").unwrap(),
            gamma: gl.get_uniform_location(prog, "gamma").unwrap(),
        }
    }

    unsafe fn apply_uniforms(
        &self,
        gl: &glow::Context,
        color_range: ColorRange,
        scan_color: ScanColorAdjustments,
    ) {
        gl.uniform_1_i32(Some(&self.range), color_range as i32);
        gl.uniform_2_f32(
            Some(&self.overscan),
            scan_color.overscan_x,
            scan_color.overscan_y,
        );
        gl.uniform_2_f32(
            Some(&self.underscan),
            (1.0 + scan_color.underscan_x).max(0.01),
            (1.0 + scan_color.underscan_y).max(0.01),
        );
        gl.uniform_1_f32(Some(&self.brightness), scan_color.brightness);
        gl.uniform_1_f32(Some(&self.gamma), scan_color.gamma);
    }
}

struct DeinterlaceProgram {
    prog: glow::Program,
    current_frame: Option<glow::UniformLocation>,
    prev_frame: Option<glow::UniformLocation>,
    prev_frame_2: Option<glow::UniformLocation>,
    has_prev2: Option<glow::UniformLocation>,
    mode: glow::UniformLocation,
    blend: glow::UniformLocation,
    motion_thresh: glow::UniformLocation,
    line_spacing: glow::UniformLocation,
    spatial_mix: glow::UniformLocation,
}

impl DeinterlaceProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_DEINTERLACE,
            },
        );
        let current_frame = gl.get_uniform_location(prog, "current_frame");
        let prev_frame = gl.get_uniform_location(prog, "prev_frame");
        let prev_frame_2 = gl.get_uniform_location(prog, "prev_frame_2");
        let has_prev2 = gl.get_uniform_location(prog, "has_prev2");
        gl.use_program(Some(prog));
        gl.uniform_1_i32(current_frame.as_ref(), 0);
        gl.uniform_1_i32(prev_frame.as_ref(), 1);
        gl.uniform_1_i32(prev_frame_2.as_ref(), 2);
        gl.use_program(None);
        Self {
            prog,
            current_frame,
            prev_frame,
            prev_frame_2,
            has_prev2,
            mode: gl.get_uniform_location(prog, "mode").unwrap(),
            blend: gl.get_uniform_location(prog, "blend_amount").unwrap(),
            motion_thresh: gl.get_uniform_location(prog, "motion_threshold").unwrap(),
            line_spacing: gl.get_uniform_location(prog, "line_spacing").unwrap(),
            spatial_mix: gl.get_uniform_location(prog, "spatial_mix").unwrap(),
        }
    }

    unsafe fn apply_uniforms(
        &self,
        gl: &glow::Context,
        deinterlace: DeinterlaceSettings,
        has_prev2: bool,
    ) {
        gl.uniform_1_i32(self.current_frame.as_ref(), 0);
        gl.uniform_1_i32(self.prev_frame.as_ref(), 1);
        gl.uniform_1_i32(self.prev_frame_2.as_ref(), 2);
        gl.uniform_1_i32(self.has_prev2.as_ref(), i32::from(has_prev2));
        gl.uniform_1_i32(Some(&self.mode), deinterlace.mode as i32);
        gl.uniform_1_f32(Some(&self.blend), deinterlace.blend);
        gl.uniform_1_f32(Some(&self.motion_thresh), deinterlace.motion_threshold);
        gl.uniform_1_f32(Some(&self.line_spacing), deinterlace.line_spacing);
        gl.uniform_1_f32(Some(&self.spatial_mix), deinterlace.spatial_mix);
    }
}

struct PassthroughProgram {
    prog: glow::Program,
    output_res: glow::UniformLocation,
    background_color: glow::UniformLocation,
    horizontal_stretch: glow::UniformLocation,
    vibrance: glow::UniformLocation,
    scaler_filter: glow::UniformLocation,
    border_crop: glow::UniformLocation,
    input_is_srgb: Option<glow::UniformLocation>,
    ocr_warp: glow::UniformLocation,
    ocr_zoom: glow::UniformLocation,
    image_aspect: glow::UniformLocation,
}

impl PassthroughProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_PASSTHROUGH,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "video_texture", 0);
        gl.use_program(None);
        Self {
            prog,
            output_res: gl.get_uniform_location(prog, "outputResolution").unwrap(),
            background_color: gl.get_uniform_location(prog, "background_color").unwrap(),
            horizontal_stretch: gl.get_uniform_location(prog, "horizontal_stretch").unwrap(),
            vibrance: gl.get_uniform_location(prog, "vibrance").unwrap(),
            scaler_filter: gl.get_uniform_location(prog, "scaler_filter").unwrap(),
            border_crop: gl.get_uniform_location(prog, "border_crop").unwrap(),
            input_is_srgb: gl.get_uniform_location(prog, "input_is_srgb"),
            ocr_warp: gl.get_uniform_location(prog, "ocr_warp").unwrap(),
            ocr_zoom: gl.get_uniform_location(prog, "ocr_zoom").unwrap(),
            image_aspect: gl.get_uniform_location(prog, "image_aspect").unwrap(),
        }
    }
}

struct FinalPassProgram {
    prog: glow::Program,
    output_res: glow::UniformLocation,
    hard_scan: glow::UniformLocation,
    hard_pix: glow::UniformLocation,
    warp_x: glow::UniformLocation,
    warp_y: glow::UniformLocation,
    shadow_mask: glow::UniformLocation,
    brightboost: glow::UniformLocation,
    hard_bloom_pix: glow::UniformLocation,
    hard_bloom_scan: glow::UniformLocation,
    bloom_amount: glow::UniformLocation,
    shape: glow::UniformLocation,
    background_color: glow::UniformLocation,
    horizontal_stretch: glow::UniformLocation,
    vibrance: glow::UniformLocation,
    border_crop: glow::UniformLocation,
}

impl FinalPassProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_FINAL,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "video_texture", 0);
        gl.use_program(None);
        Self {
            prog,
            output_res: gl.get_uniform_location(prog, "outputResolution").unwrap(),
            hard_scan: gl.get_uniform_location(prog, "hardScan").unwrap(),
            hard_pix: gl.get_uniform_location(prog, "hardPix").unwrap(),
            warp_x: gl.get_uniform_location(prog, "warpX").unwrap(),
            warp_y: gl.get_uniform_location(prog, "warpY").unwrap(),
            shadow_mask: gl.get_uniform_location(prog, "shadowMask").unwrap(),
            brightboost: gl.get_uniform_location(prog, "brightboost").unwrap(),
            hard_bloom_pix: gl.get_uniform_location(prog, "hardBloomPix").unwrap(),
            hard_bloom_scan: gl.get_uniform_location(prog, "hardBloomScan").unwrap(),
            bloom_amount: gl.get_uniform_location(prog, "bloomAmount").unwrap(),
            shape: gl.get_uniform_location(prog, "shape").unwrap(),
            background_color: gl.get_uniform_location(prog, "background_color").unwrap(),
            horizontal_stretch: gl.get_uniform_location(prog, "horizontal_stretch").unwrap(),
            vibrance: gl.get_uniform_location(prog, "vibrance").unwrap(),
            border_crop: gl.get_uniform_location(prog, "border_crop").unwrap(),
        }
    }

    unsafe fn apply_uniforms(
        &self,
        gl: &glow::Context,
        output_size: (f32, f32),
        params: &ShaderParams,
    ) {
        gl.uniform_2_f32(Some(&self.output_res), output_size.0, output_size.1);
        gl.uniform_1_f32(Some(&self.hard_scan), params.hard_scan);
        gl.uniform_1_f32(Some(&self.hard_pix), params.hard_pix);
        gl.uniform_1_f32(Some(&self.warp_x), params.warp_x);
        gl.uniform_1_f32(Some(&self.warp_y), params.warp_y);
        gl.uniform_1_f32(Some(&self.shadow_mask), params.shadow_mask);
        gl.uniform_1_f32(Some(&self.brightboost), params.brightboost);
        gl.uniform_1_f32(Some(&self.hard_bloom_pix), params.hard_bloom_pix);
        gl.uniform_1_f32(Some(&self.hard_bloom_scan), params.hard_bloom_scan);
        gl.uniform_1_f32(Some(&self.bloom_amount), params.bloom_amount);
        gl.uniform_1_f32(Some(&self.shape), params.shape);
        let bg = params.background_color;
        gl.uniform_3_f32(Some(&self.background_color), bg[0], bg[1], bg[2]);
        gl.uniform_1_f32(Some(&self.horizontal_stretch), params.horizontal_stretch);
        gl.uniform_1_f32(Some(&self.vibrance), params.vibrance);
        let bc = params.border_crop;
        gl.uniform_4_f32(Some(&self.border_crop), bc[0], bc[1], bc[2], bc[3]);
    }
}

struct CathodeProgram {
    prog: glow::Program,
    output_res: glow::UniformLocation,
    source_size: glow::UniformLocation,
    horizontal_stretch: glow::UniformLocation,
    time: glow::UniformLocation,
    intensity: glow::UniformLocation,
    frequency: glow::UniformLocation,
    randomization: glow::UniformLocation,
    electricity_glow: glow::UniformLocation,
    flicker_depth: glow::UniformLocation,
    interference: glow::UniformLocation,
    lightbulb_effect: glow::UniformLocation,
    border_crop: glow::UniformLocation,
}

impl CathodeProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_CATHODE_INTERFERENCE,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "input_texture", 0);
        gl.use_program(None);
        Self {
            prog,
            output_res: gl.get_uniform_location(prog, "outputResolution").unwrap(),
            source_size: gl.get_uniform_location(prog, "source_size").unwrap(),
            horizontal_stretch: gl.get_uniform_location(prog, "horizontal_stretch").unwrap(),
            time: gl.get_uniform_location(prog, "time").unwrap(),
            intensity: gl.get_uniform_location(prog, "intensity").unwrap(),
            frequency: gl.get_uniform_location(prog, "frequency").unwrap(),
            randomization: gl.get_uniform_location(prog, "randomization").unwrap(),
            electricity_glow: gl.get_uniform_location(prog, "electricity_glow").unwrap(),
            flicker_depth: gl.get_uniform_location(prog, "flicker_depth").unwrap(),
            interference: gl.get_uniform_location(prog, "interference").unwrap(),
            lightbulb_effect: gl.get_uniform_location(prog, "lightbulb_effect").unwrap(),
            border_crop: gl.get_uniform_location(prog, "border_crop").unwrap(),
        }
    }

    unsafe fn apply_uniforms(
        &self,
        gl: &glow::Context,
        target: &CathodePassTarget,
        cp: &CathodeInterferenceShaderParams,
    ) {
        gl.uniform_2_f32(
            Some(&self.output_res),
            target.output_size.0,
            target.output_size.1,
        );
        gl.uniform_2_f32(
            Some(&self.source_size),
            target.resolution.0 as f32,
            target.resolution.1 as f32,
        );
        gl.uniform_1_f32(Some(&self.horizontal_stretch), target.horizontal_stretch);
        gl.uniform_1_f32(Some(&self.time), target.time);
        gl.uniform_1_f32(Some(&self.intensity), cp.intensity);
        gl.uniform_1_f32(Some(&self.frequency), cp.frequency);
        gl.uniform_1_f32(Some(&self.randomization), cp.randomization);
        gl.uniform_1_f32(Some(&self.electricity_glow), cp.electricity_glow);
        gl.uniform_1_f32(Some(&self.flicker_depth), cp.flicker_depth);
        gl.uniform_1_f32(Some(&self.interference), cp.interference);
        gl.uniform_1_f32(Some(&self.lightbulb_effect), cp.lightbulb_effect);
        let bc = cp.border_crop;
        gl.uniform_4_f32(Some(&self.border_crop), bc[0], bc[1], bc[2], bc[3]);
    }
}

struct AudioReactiveGeoLocs {
    output_res: Option<glow::UniformLocation>,
    source_size: Option<glow::UniformLocation>,
    horizontal_stretch: Option<glow::UniformLocation>,
    border_crop: Option<glow::UniformLocation>,
    warp: Option<glow::UniformLocation>,
    corner_size: Option<glow::UniformLocation>,
    filter_type: Option<glow::UniformLocation>,
    time: Option<glow::UniformLocation>,
}

struct AudioReactiveSignalLocs {
    master_intensity: Option<glow::UniformLocation>,
    low_env: Option<glow::UniformLocation>,
    mid_env: Option<glow::UniformLocation>,
    high_env: Option<glow::UniformLocation>,
    transient_env: Option<glow::UniformLocation>,
    stereo_balance: Option<glow::UniformLocation>,
    spring_pos: Option<glow::UniformLocation>,
    phase_accum: Option<glow::UniformLocation>,
    deflection_shake: Option<glow::UniformLocation>,
    stereo_tug: Option<glow::UniformLocation>,
    flyback_pump: Option<glow::UniformLocation>,
    rgb_deconvergence: Option<glow::UniformLocation>,
    scanline_wave: Option<glow::UniformLocation>,
    phosphor_surge: Option<glow::UniformLocation>,
    sync_tear: Option<glow::UniformLocation>,
}

struct AudioReactiveProgram {
    prog: glow::Program,
    geo: AudioReactiveGeoLocs,
    signal: AudioReactiveSignalLocs,
}

impl AudioReactiveProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_AUDIO_REACTIVE,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "input_texture", 0);
        gl.use_program(None);
        Self {
            prog,
            geo: Self::load_geo_locs(gl, prog),
            signal: Self::load_signal_locs(gl, prog),
        }
    }

    unsafe fn load_geo_locs(gl: &glow::Context, prog: glow::Program) -> AudioReactiveGeoLocs {
        AudioReactiveGeoLocs {
            output_res: gl.get_uniform_location(prog, "outputResolution"),
            source_size: gl.get_uniform_location(prog, "source_size"),
            horizontal_stretch: gl.get_uniform_location(prog, "horizontal_stretch"),
            border_crop: gl.get_uniform_location(prog, "border_crop"),
            warp: gl.get_uniform_location(prog, "warp"),
            corner_size: gl.get_uniform_location(prog, "corner_size"),
            filter_type: gl.get_uniform_location(prog, "filter_type"),
            time: gl.get_uniform_location(prog, "time"),
        }
    }

    unsafe fn load_signal_locs(gl: &glow::Context, prog: glow::Program) -> AudioReactiveSignalLocs {
        AudioReactiveSignalLocs {
            master_intensity: gl.get_uniform_location(prog, "master_intensity"),
            low_env: gl.get_uniform_location(prog, "low_env"),
            mid_env: gl.get_uniform_location(prog, "mid_env"),
            high_env: gl.get_uniform_location(prog, "high_env"),
            transient_env: gl.get_uniform_location(prog, "transient_env"),
            stereo_balance: gl.get_uniform_location(prog, "stereo_balance"),
            spring_pos: gl.get_uniform_location(prog, "spring_pos"),
            phase_accum: gl.get_uniform_location(prog, "phase_accum"),
            deflection_shake: gl.get_uniform_location(prog, "deflection_shake"),
            stereo_tug: gl.get_uniform_location(prog, "stereo_tug"),
            flyback_pump: gl.get_uniform_location(prog, "flyback_pump"),
            rgb_deconvergence: gl.get_uniform_location(prog, "rgb_deconvergence"),
            scanline_wave: gl.get_uniform_location(prog, "scanline_wave"),
            phosphor_surge: gl.get_uniform_location(prog, "phosphor_surge"),
            sync_tear: gl.get_uniform_location(prog, "sync_tear"),
        }
    }

    unsafe fn apply_geo_uniforms(
        &self,
        gl: &glow::Context,
        target: &AudioReactivePassTarget,
        arp: &AudioReactiveShaderParams,
    ) {
        gl.uniform_2_f32(
            self.geo.output_res.as_ref(),
            target.output_size.0,
            target.output_size.1,
        );
        gl.uniform_2_f32(
            self.geo.source_size.as_ref(),
            target.resolution.0 as f32,
            target.resolution.1 as f32,
        );
        gl.uniform_1_f32(self.geo.horizontal_stretch.as_ref(), arp.horizontal_stretch);
        let bc = arp.border_crop;
        gl.uniform_4_f32(self.geo.border_crop.as_ref(), bc[0], bc[1], bc[2], bc[3]);
        gl.uniform_2_f32(self.geo.warp.as_ref(), arp.warp[0], arp.warp[1]);
        gl.uniform_1_f32(self.geo.corner_size.as_ref(), arp.corner_size);
        gl.uniform_1_i32(self.geo.filter_type.as_ref(), arp.filter_type);
        gl.uniform_1_f32(self.geo.time.as_ref(), target.time);
    }

    unsafe fn apply_signal_uniforms(&self, gl: &glow::Context, arp: &AudioReactiveShaderParams) {
        gl.uniform_1_f32(self.signal.master_intensity.as_ref(), arp.master_intensity);
        gl.uniform_1_f32(self.signal.low_env.as_ref(), arp.low_env);
        gl.uniform_1_f32(self.signal.mid_env.as_ref(), arp.mid_env);
        gl.uniform_1_f32(self.signal.high_env.as_ref(), arp.high_env);
        gl.uniform_1_f32(self.signal.transient_env.as_ref(), arp.transient_env);
        gl.uniform_1_f32(self.signal.stereo_balance.as_ref(), arp.stereo_balance);
        gl.uniform_2_f32(
            self.signal.spring_pos.as_ref(),
            arp.spring_pos[0],
            arp.spring_pos[1],
        );
        gl.uniform_1_f32(self.signal.phase_accum.as_ref(), arp.phase_accum);
        gl.uniform_1_f32(self.signal.deflection_shake.as_ref(), arp.deflection_shake);
        gl.uniform_1_f32(self.signal.stereo_tug.as_ref(), arp.stereo_tug);
        gl.uniform_1_f32(self.signal.flyback_pump.as_ref(), arp.flyback_pump);
        gl.uniform_1_f32(
            self.signal.rgb_deconvergence.as_ref(),
            arp.rgb_deconvergence,
        );
        gl.uniform_1_f32(self.signal.scanline_wave.as_ref(), arp.scanline_wave);
        gl.uniform_1_f32(self.signal.phosphor_surge.as_ref(), arp.phosphor_surge);
        gl.uniform_1_f32(self.signal.sync_tear.as_ref(), arp.sync_tear);
    }
}

struct RetroFrameProgram {
    prog: glow::Program,
    bezel_texture: glow::Texture,
    output_res: Option<glow::UniformLocation>,
    source_size: Option<glow::UniformLocation>,
    horizontal_stretch: Option<glow::UniformLocation>,
    border_crop: Option<glow::UniformLocation>,
    warp: Option<glow::UniformLocation>,
    corner_size: Option<glow::UniformLocation>,
    filter_type: Option<glow::UniformLocation>,
    time: Option<glow::UniformLocation>,
    ambient_glow: Option<glow::UniformLocation>,
    dark_mode: Option<glow::UniformLocation>,
}

impl RetroFrameProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_RETRO_FRAME,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "bezel_texture", 0);
        set_sampler_uniform(gl, prog, "video_texture", 1);
        gl.use_program(None);
        let bezel_texture = upload_embedded_rgba_texture(
            gl,
            include_bytes!("../../../assets/nec_pc98_bezel.png"),
            glow::REPEAT,
        );
        Self {
            prog,
            bezel_texture,
            output_res: gl.get_uniform_location(prog, "outputResolution"),
            source_size: gl.get_uniform_location(prog, "source_size"),
            horizontal_stretch: gl.get_uniform_location(prog, "horizontal_stretch"),
            border_crop: gl.get_uniform_location(prog, "border_crop"),
            warp: gl.get_uniform_location(prog, "warp"),
            corner_size: gl.get_uniform_location(prog, "corner_size"),
            filter_type: gl.get_uniform_location(prog, "filter_type"),
            time: gl.get_uniform_location(prog, "time"),
            ambient_glow: gl.get_uniform_location(prog, "ambient_glow"),
            dark_mode: gl.get_uniform_location(prog, "dark_mode"),
        }
    }

    unsafe fn apply_uniforms(&self, gl: &glow::Context, req: &RetroFrameRequest) {
        gl.uniform_2_f32(
            self.output_res.as_ref(),
            req.output_size.0,
            req.output_size.1,
        );
        gl.uniform_2_f32(
            self.source_size.as_ref(),
            req.resolution.0 as f32,
            req.resolution.1 as f32,
        );
        gl.uniform_1_f32(self.horizontal_stretch.as_ref(), req.horizontal_stretch);
        let bc = req.border_crop;
        gl.uniform_4_f32(self.border_crop.as_ref(), bc[0], bc[1], bc[2], bc[3]);
        gl.uniform_2_f32(self.warp.as_ref(), req.warp[0], req.warp[1]);
        gl.uniform_1_f32(self.corner_size.as_ref(), req.corner_size);
        gl.uniform_1_i32(self.filter_type.as_ref(), req.filter_type);
        gl.uniform_1_f32(self.time.as_ref(), req.time);
        gl.uniform_1_f32(self.ambient_glow.as_ref(), req.ambient_glow);
        gl.uniform_1_i32(self.dark_mode.as_ref(), i32::from(req.dark_mode));
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.prog);
        gl.delete_texture(self.bezel_texture);
    }
}

struct CrtGlassProgram {
    prog: glow::Program,
    silhouette_texture: glow::Texture,
    output_res: Option<glow::UniformLocation>,
    source_size: Option<glow::UniformLocation>,
    horizontal_stretch: Option<glow::UniformLocation>,
    border_crop: Option<glow::UniformLocation>,
    warp: Option<glow::UniformLocation>,
    corner_size: Option<glow::UniformLocation>,
    filter_type: Option<glow::UniformLocation>,
    intensity: Option<glow::UniformLocation>,
    glossiness: Option<glow::UniformLocation>,
    time: Option<glow::UniformLocation>,
    ceiling_light_enabled: Option<glow::UniformLocation>,
    photographer_enabled: Option<glow::UniformLocation>,
    photographer_intensity: Option<glow::UniformLocation>,
    flash_enabled: Option<glow::UniformLocation>,
    flash_intensity: Option<glow::UniformLocation>,
}

impl CrtGlassProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_CRT_GLASS,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "video_texture", 0);
        set_sampler_uniform(gl, prog, "silhouette_texture", 1);
        gl.use_program(None);
        let silhouette_texture = upload_embedded_rgba_texture(
            gl,
            include_bytes!("../../../assets/crt_reflection_silhouette.png"),
            glow::CLAMP_TO_EDGE,
        );
        Self {
            prog,
            silhouette_texture,
            output_res: gl.get_uniform_location(prog, "outputResolution"),
            source_size: gl.get_uniform_location(prog, "source_size"),
            horizontal_stretch: gl.get_uniform_location(prog, "horizontal_stretch"),
            border_crop: gl.get_uniform_location(prog, "border_crop"),
            warp: gl.get_uniform_location(prog, "warp"),
            corner_size: gl.get_uniform_location(prog, "corner_size"),
            filter_type: gl.get_uniform_location(prog, "filter_type"),
            intensity: gl.get_uniform_location(prog, "intensity"),
            glossiness: gl.get_uniform_location(prog, "glossiness"),
            time: gl.get_uniform_location(prog, "time"),
            ceiling_light_enabled: gl.get_uniform_location(prog, "ceiling_light_enabled"),
            photographer_enabled: gl.get_uniform_location(prog, "photographer_enabled"),
            photographer_intensity: gl.get_uniform_location(prog, "photographer_intensity"),
            flash_enabled: gl.get_uniform_location(prog, "flash_enabled"),
            flash_intensity: gl.get_uniform_location(prog, "flash_intensity"),
        }
    }

    unsafe fn apply_reflection_uniforms(
        &self,
        gl: &glow::Context,
        gp: &GlassShaderParams,
        time: f32,
    ) {
        gl.uniform_1_f32(self.intensity.as_ref(), gp.intensity);
        gl.uniform_1_f32(self.glossiness.as_ref(), gp.glossiness);
        gl.uniform_1_f32(self.time.as_ref(), time);
        gl.uniform_1_i32(
            self.ceiling_light_enabled.as_ref(),
            i32::from(gp.ceiling_light_enabled),
        );
        gl.uniform_1_i32(
            self.photographer_enabled.as_ref(),
            i32::from(gp.photographer_enabled),
        );
        gl.uniform_1_f32(
            self.photographer_intensity.as_ref(),
            gp.photographer_intensity,
        );
        gl.uniform_1_i32(self.flash_enabled.as_ref(), i32::from(gp.flash_enabled));
        gl.uniform_1_f32(self.flash_intensity.as_ref(), gp.flash_intensity);
    }

    unsafe fn apply_uniforms(
        &self,
        gl: &glow::Context,
        target: &GlassPassTarget,
        gp: &GlassShaderParams,
    ) {
        gl.uniform_2_f32(
            self.output_res.as_ref(),
            target.output_size.0,
            target.output_size.1,
        );
        gl.uniform_2_f32(
            self.source_size.as_ref(),
            target.resolution.0 as f32,
            target.resolution.1 as f32,
        );
        gl.uniform_1_f32(self.horizontal_stretch.as_ref(), gp.horizontal_stretch);
        let bc = gp.border_crop;
        gl.uniform_4_f32(self.border_crop.as_ref(), bc[0], bc[1], bc[2], bc[3]);
        gl.uniform_2_f32(self.warp.as_ref(), gp.warp[0], gp.warp[1]);
        gl.uniform_1_f32(self.corner_size.as_ref(), gp.corner_size);
        gl.uniform_1_i32(self.filter_type.as_ref(), gp.filter_type);
        self.apply_reflection_uniforms(gl, gp, target.time);
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.prog);
        gl.delete_texture(self.silhouette_texture);
    }
}

struct NightGlowProgram {
    prog: glow::Program,
    output_res: Option<glow::UniformLocation>,
    source_size: Option<glow::UniformLocation>,
    horizontal_stretch: Option<glow::UniformLocation>,
    border_crop: Option<glow::UniformLocation>,
    warp: Option<glow::UniformLocation>,
    corner_size: Option<glow::UniformLocation>,
    filter_type: Option<glow::UniformLocation>,
    intensity: Option<glow::UniformLocation>,
}

impl NightGlowProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_NIGHT_GLOW,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "video_texture", 0);
        gl.use_program(None);
        Self {
            prog,
            output_res: gl.get_uniform_location(prog, "outputResolution"),
            source_size: gl.get_uniform_location(prog, "source_size"),
            horizontal_stretch: gl.get_uniform_location(prog, "horizontal_stretch"),
            border_crop: gl.get_uniform_location(prog, "border_crop"),
            warp: gl.get_uniform_location(prog, "warp"),
            corner_size: gl.get_uniform_location(prog, "corner_size"),
            filter_type: gl.get_uniform_location(prog, "filter_type"),
            intensity: gl.get_uniform_location(prog, "glow_intensity"),
        }
    }

    unsafe fn apply_uniforms(&self, gl: &glow::Context, req: &NightGlowRequest) {
        gl.uniform_2_f32(
            self.output_res.as_ref(),
            req.output_size.0,
            req.output_size.1,
        );
        gl.uniform_2_f32(
            self.source_size.as_ref(),
            req.resolution.0 as f32,
            req.resolution.1 as f32,
        );
        gl.uniform_1_f32(self.horizontal_stretch.as_ref(), req.horizontal_stretch);
        let bc = req.border_crop;
        gl.uniform_4_f32(self.border_crop.as_ref(), bc[0], bc[1], bc[2], bc[3]);
        gl.uniform_2_f32(self.warp.as_ref(), req.warp[0], req.warp[1]);
        gl.uniform_1_f32(self.corner_size.as_ref(), req.corner_size);
        gl.uniform_1_i32(self.filter_type.as_ref(), req.filter_type);
        gl.uniform_1_f32(self.intensity.as_ref(), req.glow_intensity);
    }
}

struct OverlayProgram {
    prog: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    screen_size: Option<glow::UniformLocation>,
    offset: Option<glow::UniformLocation>,
    sampler: Option<glow::UniformLocation>,
    shadow_mask: Option<glow::UniformLocation>,
    scanline_strength: Option<glow::UniformLocation>,
    scanline_freq: Option<glow::UniformLocation>,
    brightboost: Option<glow::UniformLocation>,
}

impl OverlayProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_POPUP,
                fragment: FS_POPUP,
            },
        );
        let sampler = gl.get_uniform_location(prog, "u_sampler");
        gl.use_program(Some(prog));
        gl.uniform_1_i32(sampler.as_ref(), 0);
        gl.use_program(None);
        let (vao, vbo, ebo) = Self::create_mesh_buffers(gl);
        Self {
            prog,
            vao,
            vbo,
            ebo,
            screen_size: gl.get_uniform_location(prog, "u_screen_size"),
            offset: gl.get_uniform_location(prog, "u_offset"),
            sampler,
            shadow_mask: gl.get_uniform_location(prog, "u_shadow_mask"),
            scanline_strength: gl.get_uniform_location(prog, "u_scanline_strength"),
            scanline_freq: gl.get_uniform_location(prog, "u_scanline_freq"),
            brightboost: gl.get_uniform_location(prog, "u_brightboost"),
        }
    }

    unsafe fn create_mesh_buffers(
        gl: &glow::Context,
    ) -> (glow::VertexArray, glow::Buffer, glow::Buffer) {
        let vao = gl.create_vertex_array().expect("Cannot create popup VAO");
        let vbo = gl.create_buffer().unwrap();
        let ebo = gl.create_buffer().unwrap();
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
        let stride = std::mem::size_of::<egui::epaint::Vertex>() as i32;
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, stride, 8);
        gl.enable_vertex_attrib_array(1);
        gl.vertex_attrib_pointer_f32(2, 4, glow::UNSIGNED_BYTE, false, stride, 16);
        gl.enable_vertex_attrib_array(2);
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
        (vao, vbo, ebo)
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.prog);
        gl.delete_vertex_array(self.vao);
        gl.delete_buffer(self.vbo);
        gl.delete_buffer(self.ebo);
    }
}

struct RetroMouseProgram {
    prog: glow::Program,
    texture: glow::Texture,
    screen_size: Option<glow::UniformLocation>,
    cursor_pos: Option<glow::UniformLocation>,
    cursor_size: Option<glow::UniformLocation>,
    sampler: Option<glow::UniformLocation>,
    shadow_mask: Option<glow::UniformLocation>,
    scanline_strength: Option<glow::UniformLocation>,
    scanline_freq: Option<glow::UniformLocation>,
    brightboost: Option<glow::UniformLocation>,
}

impl RetroMouseProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_RETRO_MOUSE,
                fragment: FS_RETRO_MOUSE,
            },
        );
        let sampler = gl.get_uniform_location(prog, "u_cursor_sampler");
        gl.use_program(Some(prog));
        gl.uniform_1_i32(sampler.as_ref(), 0);
        gl.use_program(None);
        let texture = Self::upload_cursor_texture(gl);
        Self {
            prog,
            texture,
            screen_size: gl.get_uniform_location(prog, "u_screen_size"),
            cursor_pos: gl.get_uniform_location(prog, "u_cursor_pos"),
            cursor_size: gl.get_uniform_location(prog, "u_cursor_size"),
            sampler,
            shadow_mask: gl.get_uniform_location(prog, "u_shadow_mask"),
            scanline_strength: gl.get_uniform_location(prog, "u_scanline_strength"),
            scanline_freq: gl.get_uniform_location(prog, "u_scanline_freq"),
            brightboost: gl.get_uniform_location(prog, "u_brightboost"),
        }
    }

    unsafe fn upload_cursor_texture(gl: &glow::Context) -> glow::Texture {
        let texture = gl
            .create_texture()
            .expect("Cannot create retro mouse texture");
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        let cursor_pixels = generate_retro_cursor_pixels();
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            RETRO_CURSOR_WIDTH as i32,
            RETRO_CURSOR_HEIGHT as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            Some(&cursor_pixels),
        );
        configure_tex_2d_sampling(gl, glow::NEAREST);
        gl.bind_texture(glow::TEXTURE_2D, None);
        texture
    }

    unsafe fn apply_uniforms(&self, gl: &glow::Context, spec: &SoftwareMouseSpec) {
        let scale = (1.5 * spec.ppp).round().max(1.0);
        gl.uniform_2_f32(
            self.screen_size.as_ref(),
            spec.output_size.0,
            spec.output_size.1,
        );
        gl.uniform_2_f32(
            self.cursor_pos.as_ref(),
            spec.cursor_pos.0,
            spec.cursor_pos.1,
        );
        gl.uniform_2_f32(
            self.cursor_size.as_ref(),
            RETRO_CURSOR_WIDTH as f32 * scale,
            RETRO_CURSOR_HEIGHT as f32 * scale,
        );
        gl.uniform_1_i32(self.sampler.as_ref(), 0);
        gl.uniform_1_f32(self.shadow_mask.as_ref(), spec.appearance.shadow_mask);
        gl.uniform_1_f32(
            self.scanline_strength.as_ref(),
            spec.appearance.scanline_strength,
        );
        gl.uniform_1_f32(
            self.scanline_freq.as_ref(),
            (spec.output_size.1 / 240.0).max(2.0),
        );
        gl.uniform_1_f32(self.brightboost.as_ref(), spec.appearance.brightboost);
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.prog);
        gl.delete_texture(self.texture);
    }
}

struct LinearizeProgram {
    prog: glow::Program,
    sampler: Option<glow::UniformLocation>,
    overscan: Option<glow::UniformLocation>,
    underscan: Option<glow::UniformLocation>,
    brightness: Option<glow::UniformLocation>,
    gamma: Option<glow::UniformLocation>,
}

impl LinearizeProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_LINEARIZE,
            },
        );
        let built = Self {
            prog,
            sampler: gl.get_uniform_location(prog, "srgb_tex"),
            overscan: gl.get_uniform_location(prog, "overscan_offset"),
            underscan: gl.get_uniform_location(prog, "underscan_stretch"),
            brightness: gl.get_uniform_location(prog, "brightness"),
            gamma: gl.get_uniform_location(prog, "gamma"),
        };
        gl.use_program(Some(prog));
        built.apply_uniforms(gl, ScanColorAdjustments::default());
        gl.use_program(None);
        built
    }

    unsafe fn apply_uniforms(&self, gl: &glow::Context, scan_color: ScanColorAdjustments) {
        gl.uniform_1_i32(self.sampler.as_ref(), 0);
        gl.uniform_2_f32(
            self.overscan.as_ref(),
            scan_color.overscan_x,
            scan_color.overscan_y,
        );
        gl.uniform_2_f32(
            self.underscan.as_ref(),
            (1.0 + scan_color.underscan_x).max(0.01),
            (1.0 + scan_color.underscan_y).max(0.01),
        );
        gl.uniform_1_f32(self.brightness.as_ref(), scan_color.brightness);
        gl.uniform_1_f32(self.gamma.as_ref(), scan_color.gamma);
    }
}

struct PixelateProgram {
    prog: glow::Program,
    target_res: glow::UniformLocation,
}

impl PixelateProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_PIXELATE,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "video_texture", 0);
        gl.use_program(None);
        Self {
            prog,
            target_res: gl.get_uniform_location(prog, "target_resolution").unwrap(),
        }
    }
}

struct MedianProgram {
    prog: glow::Program,
    mix_amount: glow::UniformLocation,
}

impl MedianProgram {
    unsafe fn new(gl: &glow::Context) -> Self {
        let prog = compile_program(
            gl,
            ShaderSourcePair {
                vertex: VS_SRC,
                fragment: FS_MEDIAN_3X1,
            },
        );
        gl.use_program(Some(prog));
        set_sampler_uniform(gl, prog, "video_texture", 0);
        gl.use_program(None);
        Self {
            prog,
            mix_amount: gl.get_uniform_location(prog, "mix_amount").unwrap(),
        }
    }
}

unsafe fn compile_blit_program(gl: &glow::Context) -> glow::Program {
    let prog = compile_program(
        gl,
        ShaderSourcePair {
            vertex: VS_SRC,
            fragment: FS_BLIT,
        },
    );
    gl.use_program(Some(prog));
    set_sampler_uniform(gl, prog, "u_texture", 0);
    gl.use_program(None);
    prog
}

struct RendererPrograms {
    passthrough: PassthroughProgram,
    pixelate: PixelateProgram,
    median: MedianProgram,
    deinterlace: DeinterlaceProgram,
    final_pass: FinalPassProgram,
    yuv_planar: YuvProgram,
    yuyv_packed: YuvProgram,
    cathode: CathodeProgram,
    audio_reactive: AudioReactiveProgram,
    retro_frame: RetroFrameProgram,
    crt_glass: CrtGlassProgram,
    night_glow: NightGlowProgram,
    overlay: OverlayProgram,
    retro_mouse: RetroMouseProgram,
    linearize: LinearizeProgram,
    blit: glow::Program,
}

impl RendererPrograms {
    unsafe fn new(gl: &glow::Context) -> Self {
        Self {
            passthrough: PassthroughProgram::new(gl),
            pixelate: PixelateProgram::new(gl),
            median: MedianProgram::new(gl),
            deinterlace: DeinterlaceProgram::new(gl),
            final_pass: FinalPassProgram::new(gl),
            yuv_planar: YuvProgram::compile_planar(gl),
            yuyv_packed: YuvProgram::compile_yuyv(gl),
            cathode: CathodeProgram::new(gl),
            audio_reactive: AudioReactiveProgram::new(gl),
            retro_frame: RetroFrameProgram::new(gl),
            crt_glass: CrtGlassProgram::new(gl),
            night_glow: NightGlowProgram::new(gl),
            overlay: OverlayProgram::new(gl),
            retro_mouse: RetroMouseProgram::new(gl),
            linearize: LinearizeProgram::new(gl),
            blit: compile_blit_program(gl),
        }
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.passthrough.prog);
        gl.delete_program(self.pixelate.prog);
        gl.delete_program(self.median.prog);
        gl.delete_program(self.deinterlace.prog);
        gl.delete_program(self.final_pass.prog);
        gl.delete_program(self.yuv_planar.prog);
        gl.delete_program(self.yuyv_packed.prog);
        gl.delete_program(self.cathode.prog);
        gl.delete_program(self.audio_reactive.prog);
        self.retro_frame.destroy(gl);
        self.crt_glass.destroy(gl);
        gl.delete_program(self.night_glow.prog);
        self.overlay.destroy(gl);
        self.retro_mouse.destroy(gl);
        gl.delete_program(self.linearize.prog);
        gl.delete_program(self.blit);
    }
}

struct RendererBuffers {
    fbos: [glow::Framebuffer; NUM_INTERMEDIATE_PASSES],
    pass_textures: [glow::Texture; NUM_INTERMEDIATE_PASSES],
    yuv_planes: [glow::Texture; 3],
    pbos: [glow::Buffer; 3],
    post_fbos: [glow::Framebuffer; 2],
    post_textures: [glow::Texture; 2],
    ocr_fbo: glow::Framebuffer,
    ocr_texture: glow::Texture,
    ocr_pbo: glow::Buffer,
    vertex_array: glow::VertexArray,
    vbo: glow::Buffer,
}

impl RendererBuffers {
    unsafe fn new(gl: &glow::Context) -> Self {
        let (vertex_array, vbo) = create_fullscreen_quad(gl);
        Self {
            fbos: std::array::from_fn(|_| gl.create_framebuffer().unwrap()),
            pass_textures: std::array::from_fn(|_| gl.create_texture().unwrap()),
            yuv_planes: std::array::from_fn(|_| gl.create_texture().unwrap()),
            pbos: std::array::from_fn(|_| gl.create_buffer().unwrap()),
            post_fbos: std::array::from_fn(|_| gl.create_framebuffer().unwrap()),
            post_textures: std::array::from_fn(|_| gl.create_texture().unwrap()),
            ocr_fbo: gl.create_framebuffer().unwrap(),
            ocr_texture: gl.create_texture().unwrap(),
            ocr_pbo: gl.create_buffer().unwrap(),
            vertex_array,
            vbo,
        }
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        self.post_fbos
            .iter()
            .for_each(|&fbo| gl.delete_framebuffer(fbo));
        self.post_textures
            .iter()
            .for_each(|&tex| gl.delete_texture(tex));
        gl.delete_vertex_array(self.vertex_array);
        gl.delete_buffer(self.vbo);
        self.fbos.iter().for_each(|&fbo| gl.delete_framebuffer(fbo));
        self.pass_textures
            .iter()
            .for_each(|&tex| gl.delete_texture(tex));
        self.yuv_planes
            .iter()
            .for_each(|&tex| gl.delete_texture(tex));
        self.pbos.iter().for_each(|&pbo| gl.delete_buffer(pbo));
        gl.delete_framebuffer(self.ocr_fbo);
        gl.delete_texture(self.ocr_texture);
        gl.delete_buffer(self.ocr_pbo);
    }
}

struct InputCacheState {
    last_size: (u32, u32),
    last_scaler_filter: Option<u8>,
    last_pass_res: (u32, u32),
    last_frame_size: (u32, u32),
    last_frame_format: Option<Pixel>,
    last_frame_captured_at: i64,
    prev_frame_captured_at: i64,
    last_input_color_range: Option<ColorRange>,
    last_input_scan_color: ScanColorAdjustments,
    last_fft_enabled: bool,
    last_fft_thresholds: (f32, f32),
    last_fft_mask_gen: u64,
    last_fft_spectrum_rendered: bool,
    last_input_tex: Option<glow::Texture>,
    last_input_slot: Option<usize>,
    last_source_kind: Option<InputSourceKind>,
    last_fallback_tex: Option<glow::Texture>,
    last_preprocess_sig: Option<PreprocessCacheSig>,
    last_preprocess_out: Option<PreprocessOutput>,
    /// Un-interpolated pre-framegen texture so async/constant OCR always captures
    /// the crisp real frame without interrupting 60 FPS framegen on display/Replay.
    last_real_video_texture: Option<PreprocessOutput>,
    last_fsr1_active: bool,
    last_framegen_active: bool,
    history_ring: DeinterlaceHistoryRing,
}

impl Default for InputCacheState {
    fn default() -> Self {
        Self {
            last_size: (0, 0),
            last_scaler_filter: None,
            last_pass_res: (0, 0),
            last_frame_size: (0, 0),
            last_frame_format: None,
            last_frame_captured_at: -1,
            prev_frame_captured_at: -1,
            last_input_color_range: None,
            last_input_scan_color: ScanColorAdjustments::default(),
            last_fft_enabled: false,
            last_fft_thresholds: (0.0, 0.0),
            last_fft_mask_gen: 0,
            last_fft_spectrum_rendered: false,
            last_input_tex: None,
            last_input_slot: None,
            last_source_kind: None,
            last_fallback_tex: None,
            last_preprocess_sig: None,
            last_preprocess_out: None,
            last_real_video_texture: None,
            last_fsr1_active: false,
            last_framegen_active: false,
            history_ring: DeinterlaceHistoryRing::new(HISTORY_SLOTS),
        }
    }
}

impl InputCacheState {
    fn reset_history_and_input(&mut self) {
        self.history_ring.reset();
        self.prev_frame_captured_at = -1;
        self.last_frame_captured_at = -1;
        self.last_input_tex = None;
        self.last_input_slot = None;
        self.last_fallback_tex = None;
    }
}

pub struct CrtFilterRenderer {
    programs: RendererPrograms,
    buffers: RendererBuffers,
    anime4k_small: Anime4kUpscaler,
    anime4k_medium: Anime4kUpscaler,
    anime4k_large: Anime4kUpscaler,
    fsr1: Fsr1Upscaler,
    framegen: FfxFrameGen,
    pub halo: HaloRenderer,
    pub beam: BeamRenderer,

    last_video_texture: Option<glow::Texture>,
    last_video_texture_res: (u32, u32),
    last_video_tex_base_filter: i32,
    current_source_frame_id: i64,
    mipmap_tracking: Cell<MipmapTrackingState>,
    last_pixelate_key: Option<MipmapKey>,

    pub popup_primitives: Vec<egui::ClippedPrimitive>,
    /// Niconico chat comments, drawn under the CRT post effects and kept in
    /// replays/mining captures.
    pub comment_primitives: Vec<egui::ClippedPrimitive>,
    /// Twitch video alerts, drawn under the CRT post effects and kept in
    /// replays/mining captures.
    pub alert_primitives: Vec<egui::ClippedPrimitive>,
    overlay_batch: OverlayBatchBuffers,

    last_post_size: (u32, u32),
    cache: InputCacheState,

    pub fallback_captured_at_next_paint: Option<i64>,
    pub framegen_next_paint: Option<FrameGenPaintRequest>,
    pub render_fft_spectrum_next_paint: bool,
    pub capture_ocr_next_paint: bool,
    pub capture_ocr_async_next_paint: bool,
    pub ocr_recycled_buffer: Option<Vec<u8>>,
    pub last_ocr_capture: Option<(Vec<u8>, u32, u32)>,
    last_ocr_fbo_size: (u32, u32),
    ocr_pbo_size: usize,
    ocr_pending_readback: Option<PendingOcrReadback>,
}

struct PendingOcrReadback {
    fence: glow::Fence,
    width: u32,
    height: u32,
}

// SAFETY: `glow::Fence` is an opaque GL sync handle only accessed on the main thread
// while the owning GL context is current (in `paint`, `draw_passthrough`, and `destroy`).
unsafe impl Send for PendingOcrReadback {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MipmapKey {
    texture: glow::Texture,
    frame_id: i64,
    res: (u32, u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MipmapTrackingState {
    last_mipmapped: Option<MipmapKey>,
    generated_this_paint: bool,
}

#[derive(Clone, Copy, Debug)]
struct MipmapCheckInput {
    texture: glow::Texture,
    source_frame_id: i64,
    res: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputSourceKind {
    Raw,
    Fallback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreprocessSourceSig {
    Raw {
        captured_at: i64,
    },
    Fallback {
        tex: glow::Texture,
        captured_at: i64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreprocessCacheSig {
    source: PreprocessSourceSig,
    resolution: (u32, u32),
    effective_res: (u32, u32),
    scaler_filter: u8,
    fsr1_sharpness: u32,
    allow_srgb_passthrough_fastpath: bool,
    scan_and_color: [u32; 6],
    deinterlace_enabled: bool,
    deinterlace_mode: u8,
    deinterlace_params: [u32; 4],
    framegen_enabled: bool,
    framegen_show_interpolated: bool,
    framegen_params: [u32; 3],
    median_enabled: bool,
    median_mix: u32,
    fft_enabled: bool,
    fft_thresholds: [u32; 2],
    fft_gen: u64,
}

struct PreprocessCacheKeyInput {
    raw_captured_at: Option<i64>,
    fallback_texture: Option<glow::Texture>,
    fallback_captured_at: Option<i64>,
    resolution: (u32, u32),
    effective_res: (u32, u32),
    scaler_filter: u8,
    fsr1_sharpness_bits: u32,
    allow_srgb_passthrough_fastpath: bool,
    scan_and_color: [u32; 6],
    deinterlace_enabled: bool,
    deinterlace_mode: u8,
    deinterlace_params: [u32; 4],
    framegen_enabled: bool,
    framegen_show_interpolated: bool,
    framegen_params: [u32; 3],
    median_enabled: bool,
    median_mix_bits: u32,
    fft_enabled: bool,
    fft_thresholds: [u32; 2],
    fft_gen: u64,
}

#[derive(Clone, Copy, Debug)]
struct PreprocessOutput {
    texture: glow::Texture,
    res: (u32, u32),
    input_is_srgb: bool,
}

#[derive(Clone, Copy, Debug)]
struct HistorySlotRequest {
    deinterlace_enabled: bool,
    is_new_frame: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeinterlaceHistoryRing {
    slots: [usize; 3],
    head: usize,
    count: u32,
}

impl DeinterlaceHistoryRing {
    const fn new(slots: [usize; 3]) -> Self {
        Self {
            slots,
            head: 0,
            count: 0,
        }
    }

    fn reset(&mut self) {
        self.head = 0;
        self.count = 0;
    }

    fn select_write_slot(&mut self, req: HistorySlotRequest) -> usize {
        if !req.deinterlace_enabled {
            self.reset();
            return self.slots[0];
        }
        if req.is_new_frame {
            if self.count >= 1 {
                self.head = (self.head + 1) % 3;
            }
            self.count = self.count.saturating_add(1);
        } else if self.count == 0 {
            self.count = 1;
        }
        self.slots[self.head]
    }

    fn active_slots(&self) -> (usize, usize, usize, bool) {
        let curr = self.slots[self.head];
        if self.count <= 1 {
            (curr, curr, curr, false)
        } else if self.count == 2 {
            let prev1 = self.slots[(self.head + 2) % 3];
            (curr, prev1, prev1, false)
        } else {
            let prev1 = self.slots[(self.head + 2) % 3];
            let prev2 = self.slots[(self.head + 1) % 3];
            (curr, prev1, prev2, true)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlayDrawCmd {
    texture_id: egui::TextureId,
    scissor: [i32; 4],
    first_index: usize,
    index_count: i32,
}

#[derive(Default)]
struct OverlayBatchBuffers {
    vertices: Vec<egui::epaint::Vertex>,
    indices: Vec<u32>,
    draws: Vec<OverlayDrawCmd>,
}

impl OverlayBatchBuffers {
    fn clear(&mut self) {
        self.vertices.clear();
        self.indices.clear();
        self.draws.clear();
    }
}

#[derive(Clone, Copy, Debug)]
struct OverlayBatchGeometry {
    widget_rect: egui::Rect,
    output_size: (f32, f32),
    clip_limit: Option<[i32; 4]>,
}

#[derive(Clone, Copy, Debug)]
struct OverlayCrtAppearance {
    shadow_mask: f32,
    scanline_strength: f32,
    brightboost: f32,
}

impl Default for OverlayCrtAppearance {
    fn default() -> Self {
        Self {
            shadow_mask: 0.0,
            scanline_strength: 0.0,
            brightboost: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct CallerGlState {
    fbo: Option<glow::Framebuffer>,
    vao: Option<glow::VertexArray>,
    scissor_enabled: bool,
    scissor: [i32; 4],
    blend_enabled: bool,
}

#[derive(Clone, Copy, Debug)]
struct PostprocessTargets {
    upstream_fbo: Option<glow::Framebuffer>,
    needs_post_fbo: bool,
}

#[derive(Clone, Copy, Debug)]
struct PostprocessActiveFlags {
    cathode: bool,
    audio_reactive: bool,
    glass: bool,
}

struct FrameInputUploadRequest {
    is_new_frame: bool,
    target_slot: usize,
    deinterlace_filter_enabled: bool,
    target_dims: TexDims,
    scan_color: ScanColorAdjustments,
    fft: FftFilterRequest,
    render_fft_spectrum: bool,
}

struct HistoryInputRequest {
    keep_history: bool,
    target_dims: TexDims,
    scan_color: ScanColorAdjustments,
    fft: FftFilterRequest,
    render_fft_spectrum: bool,
}

#[derive(Clone, Copy, Debug)]
struct FallbackLinearizeSpec {
    fallback_texture: glow::Texture,
    target_slot: usize,
    target_dims: TexDims,
    brightness: f32,
    gamma: f32,
}

struct PreprocessChainRequest {
    fallback_texture: Option<glow::Texture>,
    fallback_captured_at: Option<i64>,
    resolution: (u32, u32),
    output_size: (f32, f32),
    scaler_filter: u8,
    fsr1_sharpness: f32,
    scan_color: ScanColorAdjustments,
    deinterlace: DeinterlaceSettings,
    framegen: FrameGenPaintRequest,
    median: MedianSettings,
    fft: FftFilterRequest,
    render_fft_spectrum: bool,
    allow_srgb_passthrough_fastpath: bool,
}

impl PreprocessChainRequest {
    fn from_paint(
        req: &PaintFrameRequest,
        framegen: FrameGenPaintRequest,
        allow_fastpath: bool,
    ) -> Self {
        Self {
            fallback_texture: req.fallback_texture,
            fallback_captured_at: req.params.fallback_captured_at,
            resolution: req.resolution,
            output_size: req.output_size,
            scaler_filter: req.params.scaler_filter,
            fsr1_sharpness: req.params.fsr1_sharpness,
            scan_color: ScanColorAdjustments::from_shader_params(&req.params),
            deinterlace: DeinterlaceSettings::from_shader_params(&req.params),
            framegen,
            median: MedianSettings::from_shader_params(&req.params),
            fft: req.fft.clone(),
            render_fft_spectrum: req.params.render_fft_spectrum,
            allow_srgb_passthrough_fastpath: allow_fastpath,
        }
    }

    fn from_passthrough(
        req: &PassthroughDrawRequest,
        fallback_captured_at: Option<i64>,
        framegen: FrameGenPaintRequest,
        render_fft_spectrum: bool,
    ) -> Self {
        Self {
            fallback_texture: req.fallback_texture,
            fallback_captured_at,
            resolution: req.resolution,
            output_size: req.output_size,
            scaler_filter: req.scaler_filter,
            fsr1_sharpness: req.fsr1_sharpness,
            scan_color: req.scan_color,
            deinterlace: req.deinterlace,
            framegen,
            median: req.median,
            fft: req.fft.clone(),
            render_fft_spectrum,
            allow_srgb_passthrough_fastpath: true,
        }
    }
}

struct PostprocessPresentRequest {
    widget_rect: egui::Rect,
    output_size: (f32, f32),
    final_input_res: (u32, u32),
    horizontal_stretch: f32,
    appearance: OverlayCrtAppearance,
    effects: PostEffectsInput,
    time: f32,
    skip_popup: bool,
    mouse: SoftwareMouseOverlay,
    caller: CallerGlState,
    needs_post_fbo: bool,
}

#[derive(Clone, Copy, Debug)]
struct PassthroughInternalRequest {
    video_texture: glow::Texture,
    resolution: (u32, u32),
    output_size: (f32, f32),
    background_color: [f32; 3],
    horizontal_stretch: f32,
    vibrance: f32,
    scaler_filter: u8,
    border_crop: [f32; 4],
    target_fbo: Option<glow::Framebuffer>,
    input_is_srgb: bool,
    ocr_projection: OcrProjection,
}

impl PassthroughInternalRequest {
    fn from_passthrough(
        req: &PassthroughDrawRequest,
        pre: PreprocessOutput,
        target_fbo: Option<glow::Framebuffer>,
    ) -> Self {
        Self {
            video_texture: pre.texture,
            resolution: pre.res,
            output_size: req.output_size,
            background_color: req.background_color,
            horizontal_stretch: req.horizontal_stretch,
            vibrance: req.vibrance,
            scaler_filter: req.scaler_filter,
            border_crop: req.border_crop,
            target_fbo,
            input_is_srgb: pre.input_is_srgb,
            ocr_projection: OcrProjection::default(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct CathodePassTarget {
    input_texture: glow::Texture,
    output_size: (f32, f32),
    resolution: (u32, u32),
    horizontal_stretch: f32,
    time: f32,
    target_fbo: Option<glow::Framebuffer>,
    scissor_enabled: bool,
}

#[derive(Clone, Copy, Debug)]
struct AudioReactivePassTarget {
    input_texture: glow::Texture,
    output_size: (f32, f32),
    resolution: (u32, u32),
    time: f32,
    target_fbo: Option<glow::Framebuffer>,
    scissor_enabled: bool,
}

#[derive(Clone, Copy, Debug)]
struct GlassPassTarget {
    input_texture: glow::Texture,
    output_size: (f32, f32),
    resolution: (u32, u32),
    time: f32,
    target_fbo: Option<glow::Framebuffer>,
    scissor_enabled: bool,
}

#[derive(Clone, Copy, Debug)]
struct OverlayBatchDrawSpec {
    output_size: (f32, f32),
    widget_rect: egui::Rect,
    appearance: OverlayCrtAppearance,
}

#[derive(Clone, Copy, Debug)]
struct SoftwareMouseSpec {
    cursor_pos: (f32, f32),
    output_size: (f32, f32),
    appearance: OverlayCrtAppearance,
    ppp: f32,
    clip_rect: Option<[i32; 4]>,
}

#[derive(Clone, Copy, Debug)]
struct FramebufferSetupSpec {
    source: TexDims,
    target: TexDims,
    scaler_filter: u8,
}

#[derive(Clone, Copy, Debug)]
struct PlaneUploadSpec {
    unit: u32,
    plane_idx: usize,
    internal_format: i32,
    format: u32,
    dims: TexDims,
    needs_realloc: bool,
}

#[derive(Clone, Copy, Debug)]
struct AsyncOcrCaptureSpec {
    source: PreprocessOutput,
    use_real_video: bool,
    run_pixelate: bool,
    source_area: Option<RenderedArea>,
    output_size: (f32, f32),
    horizontal_stretch: f32,
    scaler_filter: u8,
    border_crop: [f32; 4],
    ocr_projection: OcrProjection,
    disable_scissor_before_draw: bool,
    restore_fbo: Option<glow::Framebuffer>,
}

#[derive(Clone, Copy, Debug)]
struct ResolvedOcrTarget {
    source: PreprocessOutput,
    src_res: (u32, u32),
    target_dims: TexDims,
}

#[derive(Clone, Copy, Debug)]
struct SyncOcrCaptureSpec {
    source: PreprocessOutput,
    use_real_video: bool,
    run_pixelate: bool,
    output_size: (f32, f32),
    horizontal_stretch: f32,
    scaler_filter: u8,
    border_crop: [f32; 4],
    ocr_projection: OcrProjection,
    restore_fbo: Option<glow::Framebuffer>,
}

struct OverlayRenderTarget {
    fbo: Option<glow::Framebuffer>,
    clip_limit: Option<[i32; 4]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawUploadOutcome {
    Rendered,
    InvalidData,
    UnsupportedFormat,
}

struct SavedPixelPackState {
    old_pbo: i32,
    alignment: i32,
    row_length: i32,
    skip_rows: i32,
    skip_pixels: i32,
}

impl SavedPixelPackState {
    unsafe fn capture_and_reset(gl: &glow::Context) -> Self {
        let state = Self {
            old_pbo: gl.get_parameter_i32(glow::PIXEL_PACK_BUFFER_BINDING),
            alignment: gl.get_parameter_i32(glow::PACK_ALIGNMENT),
            row_length: gl.get_parameter_i32(glow::PACK_ROW_LENGTH),
            skip_rows: gl.get_parameter_i32(glow::PACK_SKIP_ROWS),
            skip_pixels: gl.get_parameter_i32(glow::PACK_SKIP_PIXELS),
        };
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
        gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
        gl.pixel_store_i32(glow::PACK_SKIP_ROWS, 0);
        gl.pixel_store_i32(glow::PACK_SKIP_PIXELS, 0);
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
        state
    }

    unsafe fn restore(self, gl: &glow::Context) {
        gl.bind_buffer(
            glow::PIXEL_PACK_BUFFER,
            std::num::NonZeroU32::new(self.old_pbo as u32).map(glow::NativeBuffer),
        );
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, self.alignment);
        gl.pixel_store_i32(glow::PACK_ROW_LENGTH, self.row_length);
        gl.pixel_store_i32(glow::PACK_SKIP_ROWS, self.skip_rows);
        gl.pixel_store_i32(glow::PACK_SKIP_PIXELS, self.skip_pixels);
    }
}

fn intersect_scissor_rects(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = a[0].saturating_add(a[2]).min(b[0].saturating_add(b[2]));
    let y1 = a[1].saturating_add(a[3]).min(b[1].saturating_add(b[3]));
    if x1 > x0 && y1 > y0 {
        Some([x0, y0, x1 - x0, y1 - y0])
    } else {
        None
    }
}

fn check_and_record_mipmap(state: &mut MipmapTrackingState, input: MipmapCheckInput) -> bool {
    if input.source_frame_id > 0 {
        let key = MipmapKey {
            texture: input.texture,
            frame_id: input.source_frame_id,
            res: input.res,
        };
        if state.last_mipmapped == Some(key) {
            return false;
        }
        state.last_mipmapped = Some(key);
        state.generated_this_paint = true;
        true
    } else if state.generated_this_paint {
        false
    } else {
        state.generated_this_paint = true;
        state.last_mipmapped = None;
        true
    }
}

fn resolve_preprocess_source_sig(
    raw_captured_at: Option<i64>,
    fallback_texture: Option<glow::Texture>,
    fallback_captured_at: Option<i64>,
) -> Option<PreprocessSourceSig> {
    if let Some(captured_at) = raw_captured_at {
        return (captured_at > 0).then_some(PreprocessSourceSig::Raw { captured_at });
    }
    let tex = fallback_texture?;
    let captured_at = fallback_captured_at.filter(|&ts| ts > 0)?;
    Some(PreprocessSourceSig::Fallback { tex, captured_at })
}

fn build_preprocess_cache_sig(input: &PreprocessCacheKeyInput) -> Option<PreprocessCacheSig> {
    let source = resolve_preprocess_source_sig(
        input.raw_captured_at,
        input.fallback_texture,
        input.fallback_captured_at,
    )?;
    Some(PreprocessCacheSig {
        source,
        resolution: input.resolution,
        effective_res: input.effective_res,
        scaler_filter: input.scaler_filter,
        fsr1_sharpness: input.fsr1_sharpness_bits,
        allow_srgb_passthrough_fastpath: input.allow_srgb_passthrough_fastpath,
        scan_and_color: input.scan_and_color,
        deinterlace_enabled: input.deinterlace_enabled,
        deinterlace_mode: input.deinterlace_mode,
        deinterlace_params: input.deinterlace_params,
        framegen_enabled: input.framegen_enabled,
        framegen_show_interpolated: input.framegen_show_interpolated,
        framegen_params: input.framegen_params,
        median_enabled: input.median_enabled,
        median_mix: input.median_mix_bits,
        fft_enabled: input.fft_enabled,
        fft_thresholds: input.fft_thresholds,
        fft_gen: input.fft_gen,
    })
}

fn compute_primitive_scissor(
    clip_rect: egui::Rect,
    geom: OverlayBatchGeometry,
) -> Option<[i32; 4]> {
    let ppp = geom.output_size.0 / geom.widget_rect.width();
    let out_w = geom.output_size.0 as i32;
    let out_h = geom.output_size.1 as i32;
    let min_x = (((clip_rect.min.x - geom.widget_rect.min.x) * ppp).round() as i32).clamp(0, out_w);
    let min_y = (((clip_rect.min.y - geom.widget_rect.min.y) * ppp).round() as i32).clamp(0, out_h);
    let max_x =
        (((clip_rect.max.x - geom.widget_rect.min.x) * ppp).round() as i32).clamp(min_x, out_w);
    let max_y =
        (((clip_rect.max.y - geom.widget_rect.min.y) * ppp).round() as i32).clamp(min_y, out_h);
    let scissor_w = max_x - min_x;
    let scissor_h = max_y - min_y;
    if scissor_w <= 0 || scissor_h <= 0 {
        return None;
    }
    let raw_scissor = [min_x, out_h - max_y, scissor_w, scissor_h];
    match geom.clip_limit {
        Some(limit) => intersect_scissor_rects(raw_scissor, limit),
        None => Some(raw_scissor),
    }
}

fn append_overlay_mesh(mesh: &egui::Mesh, scissor: [i32; 4], out: &mut OverlayBatchBuffers) {
    let base_vertex = out.vertices.len() as u32;
    let first_index = out.indices.len();
    let index_count = mesh.indices.len() as i32;
    out.vertices.extend_from_slice(&mesh.vertices);
    out.indices
        .extend(mesh.indices.iter().map(|&idx| idx + base_vertex));
    let can_coalesce = out
        .draws
        .last()
        .is_some_and(|last| last.texture_id == mesh.texture_id && last.scissor == scissor);
    if can_coalesce {
        if let Some(last) = out.draws.last_mut() {
            last.index_count += index_count;
        }
        return;
    }
    out.draws.push(OverlayDrawCmd {
        texture_id: mesh.texture_id,
        scissor,
        first_index,
        index_count,
    });
}

fn process_overlay_primitive(
    primitive: &egui::ClippedPrimitive,
    geom: OverlayBatchGeometry,
    out: &mut OverlayBatchBuffers,
) {
    let egui::epaint::Primitive::Mesh(mesh) = &primitive.primitive else {
        return;
    };
    if mesh.vertices.is_empty() || mesh.indices.is_empty() {
        return;
    }
    if let Some(scissor) = compute_primitive_scissor(primitive.clip_rect, geom) {
        append_overlay_mesh(mesh, scissor, out);
    }
}

fn assemble_overlay_batch(
    primitive_groups: &[&[egui::ClippedPrimitive]],
    geom: OverlayBatchGeometry,
    out: &mut OverlayBatchBuffers,
) {
    out.clear();
    if geom.widget_rect.width() <= 0.0 || geom.widget_rect.height() <= 0.0 {
        return;
    }
    primitive_groups
        .iter()
        .flat_map(|group| group.iter())
        .for_each(|primitive| process_overlay_primitive(primitive, geom, out));
}

pub fn read_framebuffer_pixels_raw(
    gl: &glow::Context,
    area: RenderedArea,
) -> Option<(Vec<u8>, u32, u32)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let mut raw_pixels = vec![0u8; (area.width * area.height * 4) as usize];
    unsafe {
        let saved = SavedPixelPackState::capture_and_reset(gl);
        gl.read_pixels(
            area.x as i32,
            area.y as i32,
            area.width as i32,
            area.height as i32,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(&mut raw_pixels),
        );
        saved.restore(gl);
    }
    Some((raw_pixels, area.width, area.height))
}

fn intermediate_texture_internal_format(pass_index: usize) -> u32 {
    match pass_index {
        // All 6 active intermediate passes store linear RGB sampled before final
        // linear->sRGB presentation; keep them in half-float to avoid dark-area banding.
        0..NUM_INTERMEDIATE_PASSES => glow::RGBA16F,
        _ => glow::RGBA8,
    }
}

fn pixelate_subrender_size(dims: TexDims) -> (u32, u32) {
    super::geometry::pixelate_size(dims.as_tuple())
}

fn pass_texture_dimensions(
    pass_index: usize,
    source_size: (u32, u32),
    effective_size: (u32, u32),
) -> (u32, u32) {
    match pass_index {
        // PASS_PIXELATE is the low-scale pixelate subrender. The final pass samples it
        // back to the output surface, preserving the existing shader order.
        PASS_PIXELATE => pixelate_subrender_size(TexDims::from(effective_size)),
        // History (0: t-1, 2: t-2), Deinterlace (1), Median (4), and Input (5) happen before any upscaling.
        PASS_HIST_1 | PASS_DEINTERLACE | PASS_HIST_2 | PASS_MEDIAN | PASS_INPUT => source_size,
        _ => effective_size,
    }
}

fn is_planar_yuv_format(format: Pixel) -> bool {
    matches!(
        format,
        Pixel::YUV422P | Pixel::YUV420P | Pixel::YUVJ422P | Pixel::YUVJ420P
    )
}

fn planar_yuv_layout(frame: &RawFrame) -> Option<(usize, usize, TexDims, TexDims)> {
    let y_end = (frame.width * frame.height) as usize;
    let chroma_w = frame.width.div_ceil(2);
    let is_422 = matches!(frame.format, Pixel::YUV422P | Pixel::YUVJ422P);
    let chroma_h = if is_422 {
        frame.height
    } else {
        frame.height.div_ceil(2)
    };
    let chroma_len = (chroma_w * chroma_h) as usize;
    let expected_len = y_end + 2 * chroma_len;
    if frame.data.len() != expected_len {
        tracing::warn!(
            "Skipping frame with invalid planar data length: expected {}, got {}",
            expected_len,
            frame.data.len()
        );
        return None;
    }
    Some((
        y_end,
        y_end + chroma_len,
        TexDims::from((frame.width, frame.height)),
        TexDims::from((chroma_w, chroma_h)),
    ))
}

unsafe fn set_tex_filter_2d(gl: &glow::Context, tex: glow::Texture, filter: i32) {
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, filter);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, filter);
    gl.bind_texture(glow::TEXTURE_2D, None);
}

fn scaler_base_filter(scaler_filter: u8) -> i32 {
    if scaler_filter == ScalerFilter::Point as u8 {
        glow::NEAREST as i32
    } else {
        glow::LINEAR as i32
    }
}

fn compute_ocr_projection(req: &PaintFrameRequest) -> OcrProjection {
    if req.flags.run_lottes {
        OcrProjection::lottes(req.params.warp_x, req.params.warp_y)
    } else if req.flags.run_halo {
        OcrProjection::halo(req.halo_params.curvature, req.halo_params.halo_zoom)
    } else if req.flags.run_beam {
        OcrProjection::beam(BeamProjectionConfig {
            curvature: req.beam_params.curvature,
            warp: [req.beam_params.warp_x, req.beam_params.warp_y],
            zoom_percent: req.beam_params.screen_scale,
        })
    } else {
        OcrProjection::default()
    }
}

fn compute_overlay_appearance(req: &PaintFrameRequest) -> OverlayCrtAppearance {
    if req.flags.run_lottes {
        OverlayCrtAppearance {
            shadow_mask: req.params.shadow_mask,
            scanline_strength: (req.params.hard_scan / 30.0).clamp(0.0, 1.0),
            brightboost: req.params.brightboost.max(1.0),
        }
    } else if req.flags.run_halo {
        OverlayCrtAppearance {
            shadow_mask: req.halo_params.shadow_mask,
            scanline_strength: 0.5,
            brightboost: req.halo_params.brightboost.max(1.0),
        }
    } else if req.flags.run_beam {
        OverlayCrtAppearance {
            shadow_mask: req.beam_params.shadow_mask,
            scanline_strength: req.beam_params.scanline_strength.clamp(0.0, 1.0),
            brightboost: req.beam_params.brightboost.max(1.0),
        }
    } else {
        OverlayCrtAppearance::default()
    }
}

fn compute_postprocess_active(effects: &PostEffectsInput) -> PostprocessActiveFlags {
    PostprocessActiveFlags {
        cathode: effects
            .cathode
            .as_ref()
            .is_some_and(|c| c.enabled && c.intensity > 0.001),
        audio_reactive: effects
            .audio_reactive
            .as_ref()
            .is_some_and(|a| a.enabled && a.master_intensity > 0.001),
        glass: effects
            .glass
            .as_ref()
            .is_some_and(|g| g.enabled && g.intensity > 0.001),
    }
}

unsafe fn allocate_rgba8_fbo_target(
    gl: &glow::Context,
    fbo: glow::Framebuffer,
    tex: glow::Texture,
    dims: TexDims,
) {
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RGBA8 as i32,
        dims.width as i32,
        dims.height as i32,
        0,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        None,
    );
    configure_tex_2d_sampling(gl, glow::LINEAR);
    bind_fbo_color_texture(gl, fbo, tex);
    gl.bind_texture(glow::TEXTURE_2D, None);
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
}

unsafe fn restore_egui_blend_state(gl: &glow::Context, blend_enabled: bool) {
    if blend_enabled {
        gl.blend_func_separate(
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
            glow::ONE_MINUS_DST_ALPHA,
            glow::ONE,
        );
    } else {
        gl.disable(glow::BLEND);
    }
}

impl CrtFilterRenderer {
    pub fn new(gl: &glow::Context) -> Self {
        unsafe {
            Self {
                programs: RendererPrograms::new(gl),
                buffers: RendererBuffers::new(gl),
                anime4k_small: Anime4kUpscaler::new(gl, Anime4kVariant::Small),
                anime4k_medium: Anime4kUpscaler::new(gl, Anime4kVariant::Medium),
                anime4k_large: Anime4kUpscaler::new(gl, Anime4kVariant::Large),
                fsr1: Fsr1Upscaler::new(gl),
                framegen: FfxFrameGen::new(gl),
                halo: HaloRenderer::new(gl),
                beam: BeamRenderer::new(gl),
                last_video_texture: None,
                last_video_texture_res: (0, 0),
                last_video_tex_base_filter: glow::LINEAR as i32,
                current_source_frame_id: 0,
                mipmap_tracking: Cell::new(MipmapTrackingState::default()),
                last_pixelate_key: None,
                popup_primitives: Vec::new(),
                comment_primitives: Vec::new(),
                alert_primitives: Vec::new(),
                overlay_batch: OverlayBatchBuffers::default(),
                last_post_size: (0, 0),
                cache: InputCacheState::default(),
                fallback_captured_at_next_paint: None,
                framegen_next_paint: None,
                render_fft_spectrum_next_paint: false,
                capture_ocr_next_paint: false,
                capture_ocr_async_next_paint: false,
                ocr_recycled_buffer: None,
                last_ocr_capture: None,
                last_ocr_fbo_size: (0, 0),
                ocr_pbo_size: 0,
                ocr_pending_readback: None,
            }
        }
    }

    /// Returns telemetry from the most recent FSR 1.0 GPU pass if FSR 1.0 produced the active frame.
    pub fn last_fsr1_run(&self) -> Option<Fsr1RunInfo> {
        if self.cache.last_fsr1_active {
            self.fsr1.last_run()
        } else {
            None
        }
    }

    /// Returns telemetry from the most recent AMD FidelityFX Frame Gen pass when active.
    pub fn last_framegen_run(&self) -> Option<FfxFrameGenRunInfo> {
        if self.cache.last_framegen_active {
            self.framegen.last_run()
        } else {
            None
        }
    }

    pub fn last_framegen_error(&self) -> Option<String> {
        self.framegen.init_error().map(str::to_string)
    }

    #[cfg(test)]
    pub unsafe fn flush_framegen_scd_sync(&mut self, gl: &glow::Context) {
        self.framegen.flush_scd_telemetry_sync(gl);
    }

    pub fn has_pending_ocr_readback(&self) -> bool {
        self.ocr_pending_readback.is_some()
    }

    fn clear_mipmap_cache(&self) {
        let mut tracking = self.mipmap_tracking.get();
        tracking.last_mipmapped = None;
        self.mipmap_tracking.set(tracking);
    }

    fn reset_mipmap_paint_flag(&self) {
        let mut tracking = self.mipmap_tracking.get();
        tracking.generated_this_paint = false;
        self.mipmap_tracking.set(tracking);
    }

    fn fft_params_changed(&self, fft: &FftFilterRequest, render_fft_spectrum: bool) -> bool {
        let Some(fft_arc) = fft.filter.as_ref() else {
            return false;
        };
        let mask_gen = fft_arc.lock().unwrap().mask_generation();
        let thresholds = (fft.mask_threshold, fft.black_threshold);
        !self.cache.last_fft_enabled
            || thresholds != self.cache.last_fft_thresholds
            || mask_gen != self.cache.last_fft_mask_gen
            || (render_fft_spectrum && !self.cache.last_fft_spectrum_rendered)
    }

    fn needs_yuv_upload(
        &self,
        frame: &RawFrame,
        req: &FrameInputUploadRequest,
        fft_changed: bool,
    ) -> bool {
        req.is_new_frame
            || self.cache.last_input_slot != Some(req.target_slot)
            || self.cache.last_input_tex.is_none()
            || (self.cache.last_fft_enabled && req.fft.filter.is_none())
            || (self.cache.last_fft_enabled && req.deinterlace_filter_enabled && fft_changed)
            || (frame.width, frame.height) != self.cache.last_frame_size
            || Some(frame.format) != self.cache.last_frame_format
            || Some(frame.color_range) != self.cache.last_input_color_range
            || req.scan_color != self.cache.last_input_scan_color
    }

    fn frame_needs_plane_realloc(&self, frame: &RawFrame) -> bool {
        (frame.width, frame.height) != self.cache.last_frame_size
            || Some(frame.format) != self.cache.last_frame_format
    }

    unsafe fn stage_pbo_bytes(&self, gl: &glow::Context, plane_idx: usize, data: &[u8]) {
        gl.bind_buffer(
            glow::PIXEL_UNPACK_BUFFER,
            Some(self.buffers.pbos[plane_idx]),
        );
        gl.buffer_data_size(
            glow::PIXEL_UNPACK_BUFFER,
            data.len() as i32,
            glow::STREAM_DRAW,
        );
        gl.buffer_sub_data_u8_slice(glow::PIXEL_UNPACK_BUFFER, 0, data);
    }

    unsafe fn upload_plane_via_pbo(&self, gl: &glow::Context, spec: PlaneUploadSpec, data: &[u8]) {
        let (w, h) = (spec.dims.width as i32, spec.dims.height as i32);
        gl.active_texture(spec.unit);
        gl.bind_texture(
            glow::TEXTURE_2D,
            Some(self.buffers.yuv_planes[spec.plane_idx]),
        );
        if spec.needs_realloc {
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                spec.internal_format,
                w,
                h,
                0,
                spec.format,
                glow::UNSIGNED_BYTE,
                None,
            );
        }
        self.stage_pbo_bytes(gl, spec.plane_idx, data);
        gl.tex_sub_image_2d(
            glow::TEXTURE_2D,
            0,
            0,
            0,
            w,
            h,
            spec.format,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::BufferOffset(0),
        );
    }

    unsafe fn upload_yuv_planar_frame(
        &mut self,
        gl: &glow::Context,
        frame: &RawFrame,
        scan_color: ScanColorAdjustments,
    ) -> RawUploadOutcome {
        let Some(layout) = planar_yuv_layout(frame) else {
            return RawUploadOutcome::InvalidData;
        };
        let needs_realloc = self.frame_needs_plane_realloc(frame);
        gl.use_program(Some(self.programs.yuv_planar.prog));
        self.upload_planar_planes(gl, frame, layout, needs_realloc);
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        self.programs
            .yuv_planar
            .apply_uniforms(gl, frame.color_range, scan_color);
        if needs_realloc {
            self.cache.last_frame_size = (frame.width, frame.height);
            self.cache.last_frame_format = Some(frame.format);
        }
        RawUploadOutcome::Rendered
    }

    unsafe fn upload_planar_planes(
        &self,
        gl: &glow::Context,
        frame: &RawFrame,
        layout: (usize, usize, TexDims, TexDims),
        needs_realloc: bool,
    ) {
        let (y_end, u_end, luma_dims, chroma_dims) = layout;
        let planes = [
            (glow::TEXTURE0, 0, luma_dims, &frame.data[0..y_end]),
            (glow::TEXTURE1, 1, chroma_dims, &frame.data[y_end..u_end]),
            (glow::TEXTURE2, 2, chroma_dims, &frame.data[u_end..]),
        ];
        planes.iter().for_each(|&(unit, plane_idx, dims, data)| {
            let spec = PlaneUploadSpec {
                unit,
                plane_idx,
                internal_format: glow::R8 as i32,
                format: glow::RED,
                dims,
                needs_realloc,
            };
            self.upload_plane_via_pbo(gl, spec, data);
        });
    }

    unsafe fn upload_packed_rgba_plane(
        &mut self,
        gl: &glow::Context,
        frame: &RawFrame,
        dims: TexDims,
    ) {
        let needs_realloc = self.frame_needs_plane_realloc(frame);
        let spec = PlaneUploadSpec {
            unit: glow::TEXTURE0,
            plane_idx: 0,
            internal_format: glow::RGBA8 as i32,
            format: glow::RGBA,
            dims,
            needs_realloc,
        };
        self.upload_plane_via_pbo(gl, spec, &frame.data);
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        if needs_realloc {
            self.cache.last_frame_size = (frame.width, frame.height);
            self.cache.last_frame_format = Some(frame.format);
        }
    }

    unsafe fn upload_yuyv_packed_frame(
        &mut self,
        gl: &glow::Context,
        frame: &RawFrame,
        scan_color: ScanColorAdjustments,
    ) -> RawUploadOutcome {
        let expected_len = (frame.width * frame.height * 2) as usize;
        if frame.data.len() != expected_len {
            tracing::warn!(
                "Skipping frame with invalid YUYV data length: expected {}, got {}",
                expected_len,
                frame.data.len()
            );
            return RawUploadOutcome::InvalidData;
        }
        gl.use_program(Some(self.programs.yuyv_packed.prog));
        self.upload_packed_rgba_plane(gl, frame, TexDims::from((frame.width / 2, frame.height)));
        self.programs
            .yuyv_packed
            .apply_uniforms(gl, frame.color_range, scan_color);
        RawUploadOutcome::Rendered
    }

    unsafe fn upload_rgba_linearize_frame(
        &mut self,
        gl: &glow::Context,
        frame: &RawFrame,
        scan_color: ScanColorAdjustments,
    ) -> RawUploadOutcome {
        let expected_len = (frame.width * frame.height * 4) as usize;
        if frame.data.len() != expected_len {
            tracing::warn!(
                "Skipping frame with invalid RGBA data length: expected {}, got {}",
                expected_len,
                frame.data.len()
            );
            return RawUploadOutcome::InvalidData;
        }
        gl.use_program(Some(self.programs.linearize.prog));
        self.upload_packed_rgba_plane(gl, frame, TexDims::from((frame.width, frame.height)));
        self.programs.linearize.apply_uniforms(gl, scan_color);
        RawUploadOutcome::Rendered
    }

    unsafe fn upload_raw_frame_to_slot(
        &mut self,
        gl: &glow::Context,
        frame: &RawFrame,
        req: &FrameInputUploadRequest,
    ) -> RawUploadOutcome {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.buffers.fbos[req.target_slot]));
        gl.viewport(
            0,
            0,
            req.target_dims.width as i32,
            req.target_dims.height as i32,
        );
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.clear(glow::COLOR_BUFFER_BIT);
        let outcome = if is_planar_yuv_format(frame.format) {
            self.upload_yuv_planar_frame(gl, frame, req.scan_color)
        } else if frame.format == Pixel::YUYV422 {
            self.upload_yuyv_packed_frame(gl, frame, req.scan_color)
        } else if frame.format == Pixel::RGBA {
            self.upload_rgba_linearize_frame(gl, frame, req.scan_color)
        } else {
            tracing::warn!("Skipping unsupported pixel format: {:?}", frame.format);
            RawUploadOutcome::UnsupportedFormat
        };
        if outcome == RawUploadOutcome::Rendered {
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.cache.last_input_slot = Some(req.target_slot);
            self.cache.last_input_color_range = Some(frame.color_range);
            self.cache.last_input_scan_color = req.scan_color;
        }
        outcome
    }

    unsafe fn persist_fft_for_history(
        &self,
        gl: &glow::Context,
        tex: glow::Texture,
        req: &FrameInputUploadRequest,
    ) -> glow::Texture {
        if !req.deinterlace_filter_enabled || tex == self.buffers.pass_textures[req.target_slot] {
            return tex;
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.buffers.fbos[req.target_slot]));
        gl.viewport(
            0,
            0,
            req.target_dims.width as i32,
            req.target_dims.height as i32,
        );
        gl.use_program(Some(self.programs.blit));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.bind_texture(glow::TEXTURE_2D, None);
        self.buffers.pass_textures[req.target_slot]
    }

    unsafe fn apply_fft_if_enabled(
        &mut self,
        gl: &glow::Context,
        frame_dims: TexDims,
        req: &FrameInputUploadRequest,
        need_fft: bool,
    ) -> glow::Texture {
        let input_tex = self.buffers.pass_textures[req.target_slot];
        let Some(fft_arc) = req.fft.filter.as_ref() else {
            self.cache.last_fft_enabled = false;
            self.cache.last_fft_spectrum_rendered = false;
            return input_tex;
        };
        if !need_fft {
            return self.cache.last_input_tex.unwrap_or(input_tex);
        }
        let mut fft = fft_arc.lock().unwrap();
        let mask_gen = fft.mask_generation();
        let fft_req = FftApplyRequest {
            input_texture: input_tex,
            orig_size: frame_dims,
            mask_threshold: req.fft.mask_threshold,
            black_threshold: req.fft.black_threshold,
            render_spectrum: req.render_fft_spectrum,
        };
        let mut tex = fft.apply(gl, fft_req);
        let filter = scaler_base_filter(self.cache.last_scaler_filter.unwrap_or(0));
        set_tex_filter_2d(gl, tex, filter);
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        tex = self.persist_fft_for_history(gl, tex, req);
        self.cache.last_fft_enabled = true;
        self.cache.last_fft_thresholds = (req.fft.mask_threshold, req.fft.black_threshold);
        self.cache.last_fft_mask_gen = mask_gen;
        self.cache.last_fft_spectrum_rendered = req.render_fft_spectrum;
        tex
    }

    /// Private helper to decode a raw YUV frame into an RGB texture and optionally apply the FFT filter.
    /// Returns the texture containing the result (`self.buffers.pass_textures[target_slot]` or the FFT output).
    unsafe fn prepare_input_texture(
        &mut self,
        gl: &glow::Context,
        frame: &RawFrame,
        req: &FrameInputUploadRequest,
    ) -> glow::Texture {
        let fft_changed = self.fft_params_changed(&req.fft, req.render_fft_spectrum);
        let need_yuv_upload = self.needs_yuv_upload(frame, req, fft_changed);
        if need_yuv_upload
            && self.upload_raw_frame_to_slot(gl, frame, req) == RawUploadOutcome::InvalidData
        {
            return self.buffers.pass_textures[req.target_slot];
        }
        let frame_dims = TexDims::from((frame.width, frame.height));
        let tex = self.apply_fft_if_enabled(gl, frame_dims, req, need_yuv_upload || fft_changed);
        self.cache.last_input_tex = Some(tex);
        tex
    }

    unsafe fn linearize_fallback_texture_into(
        &mut self,
        gl: &glow::Context,
        spec: &FallbackLinearizeSpec,
    ) -> glow::Texture {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.buffers.fbos[spec.target_slot]));
        gl.viewport(
            0,
            0,
            spec.target_dims.width as i32,
            spec.target_dims.height as i32,
        );
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.use_program(Some(self.programs.linearize.prog));
        self.programs.linearize.apply_uniforms(
            gl,
            ScanColorAdjustments {
                brightness: spec.brightness,
                gamma: spec.gamma,
                ..Default::default()
            },
        );
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(spec.fallback_texture));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.bind_texture(glow::TEXTURE_2D, None);
        self.buffers.pass_textures[spec.target_slot]
    }

    unsafe fn update_frame_history_and_prepare_input(
        &mut self,
        gl: &glow::Context,
        raw_frame: Option<&RawFrame>,
        req: &HistoryInputRequest,
    ) -> Option<glow::Texture> {
        let frame = raw_frame?;
        if self.cache.last_source_kind != Some(InputSourceKind::Raw) {
            self.cache.reset_history_and_input();
            self.cache.last_source_kind = Some(InputSourceKind::Raw);
        }
        let is_new_frame = frame.captured_at != self.cache.last_frame_captured_at;
        let slot_req = HistorySlotRequest {
            deinterlace_enabled: req.keep_history,
            is_new_frame,
        };
        let target_slot = self.cache.history_ring.select_write_slot(slot_req);
        let upload_req = FrameInputUploadRequest {
            is_new_frame,
            target_slot,
            deinterlace_filter_enabled: req.keep_history,
            target_dims: req.target_dims,
            scan_color: req.scan_color,
            fft: req.fft.clone(),
            render_fft_spectrum: req.render_fft_spectrum,
        };
        let tex = self.prepare_input_texture(gl, frame, &upload_req);
        if is_new_frame {
            self.cache.prev_frame_captured_at = self.cache.last_frame_captured_at;
            self.cache.last_frame_captured_at = frame.captured_at;
        }
        gl.viewport(
            0,
            0,
            req.target_dims.width as i32,
            req.target_dims.height as i32,
        );
        Some(tex)
    }

    unsafe fn setup_post_framebuffer(&mut self, gl: &glow::Context, dims: TexDims) {
        let clamped = dims.clamped();
        if clamped.as_tuple() == self.last_post_size {
            return;
        }
        self.buffers
            .post_fbos
            .iter()
            .zip(self.buffers.post_textures.iter())
            .for_each(|(&fbo, &tex)| allocate_rgba8_fbo_target(gl, fbo, tex, clamped));
        self.last_post_size = clamped.as_tuple();
    }

    unsafe fn setup_ocr_framebuffer(&mut self, gl: &glow::Context, dims: TexDims) {
        let clamped = dims.clamped();
        if clamped.as_tuple() == self.last_ocr_fbo_size {
            return;
        }
        allocate_rgba8_fbo_target(gl, self.buffers.ocr_fbo, self.buffers.ocr_texture, clamped);
        self.last_ocr_fbo_size = clamped.as_tuple();
    }

    unsafe fn finish_async_ocr_readback(
        &mut self,
        gl: &glow::Context,
        pending: PendingOcrReadback,
    ) {
        gl.delete_sync(pending.fence);
        let byte_len = (pending.width as usize) * (pending.height as usize) * 4;
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(self.buffers.ocr_pbo));
        let mut buf = self.ocr_recycled_buffer.take().unwrap_or_default();
        if buf.len() != byte_len {
            buf.resize(byte_len, 0);
        }
        let ptr = gl.map_buffer_range(
            glow::PIXEL_PACK_BUFFER,
            0,
            byte_len as i32,
            glow::MAP_READ_BIT,
        );
        if !ptr.is_null() {
            std::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), byte_len);
            gl.unmap_buffer(glow::PIXEL_PACK_BUFFER);
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            self.last_ocr_capture = Some((buf, pending.width, pending.height));
        } else {
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            self.ocr_recycled_buffer = Some(buf);
        }
    }

    unsafe fn poll_async_ocr_readback(&mut self, gl: &glow::Context) {
        let Some(pending) = &self.ocr_pending_readback else {
            return;
        };
        let status = gl.client_wait_sync(pending.fence, 0, 0);
        if status == glow::ALREADY_SIGNALED || status == glow::CONDITION_SATISFIED {
            let pending = self.ocr_pending_readback.take().unwrap();
            self.finish_async_ocr_readback(gl, pending);
        } else if status == glow::WAIT_FAILED {
            let pending = self.ocr_pending_readback.take().unwrap();
            gl.delete_sync(pending.fence);
        }
    }

    unsafe fn start_async_ocr_readback(&mut self, gl: &glow::Context, area: RenderedArea) {
        if area.width == 0 || area.height == 0 || self.ocr_pending_readback.is_some() {
            return;
        }
        let byte_len = (area.width as usize) * (area.height as usize) * 4;
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(self.buffers.ocr_pbo));
        if self.ocr_pbo_size != byte_len {
            gl.buffer_data_size(glow::PIXEL_PACK_BUFFER, byte_len as i32, glow::STREAM_READ);
            self.ocr_pbo_size = byte_len;
        }
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
        gl.read_pixels(
            area.x as i32,
            area.y as i32,
            area.width as i32,
            area.height as i32,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::BufferOffset(0),
        );
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
        if let Ok(fence) = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0) {
            self.ocr_pending_readback = Some(PendingOcrReadback {
                fence,
                width: area.width,
                height: area.height,
            });
        }
    }

    fn select_ocr_source(
        &self,
        fallback: PreprocessOutput,
        use_real_video: bool,
    ) -> PreprocessOutput {
        if use_real_video {
            self.cache.last_real_video_texture.unwrap_or(fallback)
        } else {
            fallback
        }
    }

    unsafe fn capture_ocr_async_if_requested(
        &mut self,
        gl: &glow::Context,
        spec: &AsyncOcrCaptureSpec,
    ) {
        if !self.capture_ocr_async_next_paint {
            return;
        }
        self.capture_ocr_async_next_paint = false;
        if self.ocr_pending_readback.is_some() || self.last_ocr_capture.is_some() {
            return;
        }
        let ocr_source = self.select_ocr_source(spec.source, spec.use_real_video);
        let ocr_res = if spec.run_pixelate {
            pixelate_subrender_size(TexDims::from(ocr_source.res))
        } else {
            ocr_source.res
        };
        let area = spec.source_area.unwrap_or_else(|| {
            RenderedArea::fit(ocr_res, spec.output_size, spec.horizontal_stretch)
        });
        if area.width == 0 || area.height == 0 {
            return;
        }
        let ocr_max_dim = ocr_res.0.max(ocr_res.1).clamp(1280, 1920);
        let scaled = crate::ocr::screen_ai::calculate_screen_ai_target_dimensions(
            crate::ocr::models::ImageSize {
                width: area.width,
                height: area.height,
            },
            ocr_max_dim,
        );
        let target = ResolvedOcrTarget {
            source: ocr_source,
            src_res: ocr_res,
            target_dims: TexDims::from((scaled.width, scaled.height)).clamped(),
        };
        self.dispatch_async_ocr_capture(gl, target, spec);
    }

    unsafe fn dispatch_async_ocr_capture(
        &mut self,
        gl: &glow::Context,
        target: ResolvedOcrTarget,
        spec: &AsyncOcrCaptureSpec,
    ) {
        self.setup_ocr_framebuffer(gl, target.target_dims);
        let (tw, th) = (target.target_dims.width, target.target_dims.height);
        let stretch = if target.src_res.0 > 0 && target.src_res.1 > 0 {
            (tw as f32 * target.src_res.1 as f32) / (th as f32 * target.src_res.0 as f32)
        } else {
            spec.horizontal_stretch
        };
        if spec.disable_scissor_before_draw {
            gl.disable(glow::SCISSOR_TEST);
        }
        let pass_req = PassthroughInternalRequest {
            video_texture: target.source.texture,
            resolution: target.src_res,
            output_size: (tw as f32, th as f32),
            background_color: [0.0, 0.0, 0.0],
            horizontal_stretch: stretch,
            vibrance: 1.0,
            scaler_filter: spec.scaler_filter,
            border_crop: spec.border_crop,
            target_fbo: Some(self.buffers.ocr_fbo),
            input_is_srgb: target.source.input_is_srgb,
            ocr_projection: spec.ocr_projection,
        };
        let _ = self.draw_passthrough_internal(gl, &pass_req);
        let area = RenderedArea {
            x: 0,
            y: 0,
            width: tw,
            height: th,
        };
        self.start_async_ocr_readback(gl, area);
        gl.bind_framebuffer(glow::FRAMEBUFFER, spec.restore_fbo);
    }

    unsafe fn capture_ocr_sync_in_paint(&mut self, gl: &glow::Context, spec: &SyncOcrCaptureSpec) {
        if !self.capture_ocr_next_paint {
            return;
        }
        self.capture_ocr_next_paint = false;
        let ocr_source = self.select_ocr_source(spec.source, spec.use_real_video);
        let ocr_res = if spec.run_pixelate {
            pixelate_subrender_size(TexDims::from(ocr_source.res))
        } else {
            ocr_source.res
        };
        self.setup_post_framebuffer(
            gl,
            TexDims::from((spec.output_size.0 as u32, spec.output_size.1 as u32)),
        );
        let clean_area = self.draw_passthrough_internal(
            gl,
            &PassthroughInternalRequest {
                video_texture: ocr_source.texture,
                resolution: ocr_res,
                output_size: spec.output_size,
                background_color: [0.0, 0.0, 0.0],
                horizontal_stretch: spec.horizontal_stretch,
                vibrance: 1.0,
                scaler_filter: spec.scaler_filter,
                border_crop: spec.border_crop,
                target_fbo: Some(self.buffers.post_fbos[0]),
                input_is_srgb: ocr_source.input_is_srgb,
                ocr_projection: spec.ocr_projection,
            },
        );
        self.last_ocr_capture = read_framebuffer_pixels_raw(gl, clean_area);
        gl.bind_framebuffer(glow::FRAMEBUFFER, spec.restore_fbo);
    }

    fn compute_effective_res(
        &self,
        scaler: ScalerFilter,
        src_dims: TexDims,
        dst_dims: TexDims,
    ) -> (u32, u32) {
        match scaler {
            ScalerFilter::Anime4kSmall => self.anime4k_small.get_upscaled_size(src_dims, dst_dims),
            ScalerFilter::Anime4kMedium => {
                self.anime4k_medium.get_upscaled_size(src_dims, dst_dims)
            }
            ScalerFilter::Anime4kLarge => self.anime4k_large.get_upscaled_size(src_dims, dst_dims),
            ScalerFilter::Fsr1 => self.fsr1.get_upscaled_size(src_dims, dst_dims),
            _ => src_dims.as_tuple(),
        }
    }

    unsafe fn ensure_chain_framebuffers(
        &mut self,
        gl: &glow::Context,
        req: &PreprocessChainRequest,
        effective_res: (u32, u32),
    ) {
        if self.cache.last_size == req.resolution
            && self.cache.last_scaler_filter == Some(req.scaler_filter)
            && self.cache.last_pass_res == effective_res
        {
            return;
        }
        self.setup_framebuffers(
            gl,
            FramebufferSetupSpec {
                source: TexDims::from(req.resolution),
                target: TexDims::from((req.output_size.0 as u32, req.output_size.1 as u32)),
                scaler_filter: req.scaler_filter,
            },
        );
        self.cache.last_size = req.resolution;
        self.cache.last_scaler_filter = Some(req.scaler_filter);
        self.cache.last_pass_res = effective_res;
        self.cache.last_preprocess_sig = None;
        self.cache.last_preprocess_out = None;
        self.cache.last_real_video_texture = None;
        self.clear_mipmap_cache();
        self.last_pixelate_key = None;
        self.cache.reset_history_and_input();
        self.framegen.reset_history();
    }

    fn chain_fft_generation(raw_captured_at: Option<i64>, fft: &FftFilterRequest) -> u64 {
        raw_captured_at
            .and(fft.filter.as_ref())
            .and_then(|arc| arc.lock().ok().map(|f| f.mask_generation()))
            .unwrap_or(0)
    }

    fn fsr1_cache_bits(scaler_filter: u8, sharpness: f32) -> u32 {
        if ScalerFilter::from_u8(scaler_filter) == ScalerFilter::Fsr1 {
            sharpness.to_bits()
        } else {
            0
        }
    }

    fn framegen_cache_bits(fg: FrameGenPaintRequest) -> [u32; 3] {
        if fg.enabled {
            fg.params.cache_bits()
        } else {
            [0; 3]
        }
    }

    fn build_chain_cache_key_input(
        raw_captured_at: Option<i64>,
        req: &PreprocessChainRequest,
        effective_res: (u32, u32),
        allow_fastpath: bool,
    ) -> PreprocessCacheKeyInput {
        let fg = req.framegen;
        let fft_thresholds = [
            req.fft.mask_threshold.to_bits(),
            req.fft.black_threshold.to_bits(),
        ];
        PreprocessCacheKeyInput {
            raw_captured_at,
            fallback_texture: req.fallback_texture,
            fallback_captured_at: req.fallback_captured_at,
            resolution: req.resolution,
            effective_res,
            scaler_filter: req.scaler_filter,
            fsr1_sharpness_bits: Self::fsr1_cache_bits(req.scaler_filter, req.fsr1_sharpness),
            allow_srgb_passthrough_fastpath: allow_fastpath,
            scan_and_color: req.scan_color.cache_bits(),
            deinterlace_enabled: req.deinterlace.enabled,
            deinterlace_mode: req.deinterlace.mode,
            deinterlace_params: req.deinterlace.cache_bits(),
            framegen_enabled: fg.enabled,
            framegen_show_interpolated: fg.enabled && fg.show_interpolated,
            framegen_params: Self::framegen_cache_bits(fg),
            median_enabled: req.median.enabled,
            median_mix_bits: req.median.mix.to_bits(),
            fft_enabled: raw_captured_at.is_some() && req.fft.filter.is_some(),
            fft_thresholds,
            fft_gen: Self::chain_fft_generation(raw_captured_at, &req.fft),
        }
    }

    fn compute_chain_cache_sig(
        &self,
        raw_captured_at: Option<i64>,
        req: &PreprocessChainRequest,
        effective_res: (u32, u32),
        allow_fastpath: bool,
    ) -> Option<PreprocessCacheSig> {
        let key_in =
            Self::build_chain_cache_key_input(raw_captured_at, req, effective_res, allow_fastpath);
        build_preprocess_cache_sig(&key_in)
    }

    fn can_use_fallback_fastpath(req: &PreprocessChainRequest, allow_fastpath: bool) -> bool {
        let scaler = ScalerFilter::from_u8(req.scaler_filter);
        let is_gpu_upscaler = matches!(
            scaler,
            ScalerFilter::Anime4kSmall
                | ScalerFilter::Anime4kMedium
                | ScalerFilter::Anime4kLarge
                | ScalerFilter::Fsr1
        );
        allow_fastpath
            && !req.deinterlace.enabled
            && !req.framegen.enabled
            && !req.median.enabled
            && !is_gpu_upscaler
            && (req.scan_color.brightness - 1.0).abs() <= 0.0001
            && (req.scan_color.gamma - 1.0).abs() <= 0.0001
    }

    fn apply_fallback_fastpath(
        &mut self,
        tex: glow::Texture,
        captured_at: Option<i64>,
    ) -> (glow::Texture, bool) {
        self.cache.reset_history_and_input();
        self.cache.last_source_kind = Some(InputSourceKind::Fallback);
        self.cache.last_fallback_tex = Some(tex);
        self.cache.last_frame_captured_at = captured_at.unwrap_or(-1);
        (tex, true)
    }

    fn record_fallback_linearized(
        &mut self,
        tex: glow::Texture,
        target_slot: usize,
        is_new: bool,
        captured_at: Option<i64>,
    ) {
        self.cache.last_fallback_tex = Some(tex);
        self.cache.last_input_slot = Some(target_slot);
        self.cache.last_input_tex = None;
        if is_new {
            self.cache.prev_frame_captured_at = self.cache.last_frame_captured_at;
        }
        self.cache.last_frame_captured_at = captured_at.unwrap_or(-1);
    }

    unsafe fn prepare_fallback_texture_input(
        &mut self,
        gl: &glow::Context,
        tex: glow::Texture,
        req: &PreprocessChainRequest,
        allow_fastpath: bool,
    ) -> (glow::Texture, bool) {
        let captured_at = req.fallback_captured_at.filter(|&ts| ts > 0);
        if Self::can_use_fallback_fastpath(req, allow_fastpath) {
            return self.apply_fallback_fastpath(tex, captured_at);
        }
        if self.cache.last_source_kind != Some(InputSourceKind::Fallback) {
            self.cache.reset_history_and_input();
            self.cache.last_source_kind = Some(InputSourceKind::Fallback);
        }
        let is_new = captured_at.is_none_or(|ts| {
            ts != self.cache.last_frame_captured_at || self.cache.last_fallback_tex != Some(tex)
        });
        let slot_req = HistorySlotRequest {
            deinterlace_enabled: req.deinterlace.enabled || req.framegen.enabled,
            is_new_frame: is_new,
        };
        let target_slot = self.cache.history_ring.select_write_slot(slot_req);
        let spec = FallbackLinearizeSpec {
            fallback_texture: tex,
            target_slot,
            target_dims: TexDims::from(req.resolution),
            brightness: req.scan_color.brightness,
            gamma: req.scan_color.gamma,
        };
        let out_tex = self.linearize_fallback_texture_into(gl, &spec);
        self.record_fallback_linearized(tex, target_slot, is_new, captured_at);
        (out_tex, false)
    }

    unsafe fn run_deinterlace_pass(
        &self,
        gl: &glow::Context,
        current_tex: glow::Texture,
        resolution: (u32, u32),
        deinterlace: DeinterlaceSettings,
    ) -> glow::Texture {
        let (_, prev1_slot, prev2_slot, has_prev2) = self.cache.history_ring.active_slots();
        let prev1_tex = if self.cache.history_ring.count >= 2 {
            self.buffers.pass_textures[prev1_slot]
        } else {
            current_tex
        };
        let prev2_tex = if has_prev2 {
            self.buffers.pass_textures[prev2_slot]
        } else {
            prev1_tex
        };
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.buffers.fbos[PASS_DEINTERLACE]));
        gl.viewport(0, 0, resolution.0 as i32, resolution.1 as i32);
        gl.use_program(Some(self.programs.deinterlace.prog));
        self.programs
            .deinterlace
            .apply_uniforms(gl, deinterlace, has_prev2);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(current_tex));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(prev1_tex));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, Some(prev2_tex));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.active_texture(glow::TEXTURE0);
        self.buffers.pass_textures[PASS_DEINTERLACE]
    }

    unsafe fn run_framegen_pass(
        &mut self,
        gl: &glow::Context,
        curr_captured_at: i64,
        req: &PreprocessChainRequest,
        current_tex: glow::Texture,
    ) -> glow::Texture {
        if !req.framegen.enabled {
            if self.cache.last_framegen_active {
                self.framegen.reset_history();
            }
            self.cache.last_framegen_active = false;
            return current_tex;
        }
        let (_, prev1_slot, _, _) = self.cache.history_ring.active_slots();
        let has_prev = self.cache.history_ring.count >= 2 && self.cache.prev_frame_captured_at > 0;
        let prev_tex = if has_prev {
            self.buffers.pass_textures[prev1_slot]
        } else {
            current_tex
        };
        let fg_req = FrameGenRequest {
            prev_tex,
            curr_tex: current_tex,
            prev_captured_at: self.cache.prev_frame_captured_at,
            curr_captured_at,
            size: TexDims::from(req.resolution),
            show_interpolated: req.framegen.show_interpolated && has_prev,
            params: req.framegen.params,
        };
        let interp_out = self.framegen.interpolate(gl, fg_req);
        if interp_out != current_tex {
            set_tex_filter_2d(gl, interp_out, scaler_base_filter(req.scaler_filter));
        }
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.viewport(0, 0, req.resolution.0 as i32, req.resolution.1 as i32);
        self.cache.last_framegen_active = true;
        interp_out
    }

    unsafe fn run_median_pass(
        &self,
        gl: &glow::Context,
        current_tex: glow::Texture,
        current_res: (u32, u32),
        median: MedianSettings,
    ) -> glow::Texture {
        if !median.enabled {
            return current_tex;
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.buffers.fbos[PASS_MEDIAN]));
        gl.viewport(0, 0, current_res.0 as i32, current_res.1 as i32);
        gl.use_program(Some(self.programs.median.prog));
        gl.uniform_1_f32(Some(&self.programs.median.mix_amount), median.mix);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(current_tex));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        self.buffers.pass_textures[PASS_MEDIAN]
    }

    unsafe fn run_upscaler_pass(
        &mut self,
        gl: &glow::Context,
        req: &PreprocessChainRequest,
        current_tex: glow::Texture,
        current_res: (u32, u32),
    ) -> (glow::Texture, (u32, u32)) {
        let scaler = ScalerFilter::from_u8(req.scaler_filter);
        let source = TexDims::from(current_res);
        let target = TexDims::from((req.output_size.0 as u32, req.output_size.1 as u32));
        let anime4k_req = Anime4kUpscaleRequest {
            input_tex: current_tex,
            source,
            target,
        };
        let upscaled = match scaler {
            ScalerFilter::Anime4kSmall => Some(self.anime4k_small.upscale(gl, anime4k_req)),
            ScalerFilter::Anime4kMedium => Some(self.anime4k_medium.upscale(gl, anime4k_req)),
            ScalerFilter::Anime4kLarge => Some(self.anime4k_large.upscale(gl, anime4k_req)),
            ScalerFilter::Fsr1 => Some(self.fsr1.upscale(
                gl,
                Fsr1UpscaleRequest {
                    input_tex: current_tex,
                    source,
                    target,
                    sharpness: req.fsr1_sharpness,
                },
            )),
            _ => None,
        };
        match upscaled {
            Some((tex, w, h)) => (tex, (w, h)),
            None => (current_tex, current_res),
        }
    }

    unsafe fn resolve_chain_input(
        &mut self,
        gl: &glow::Context,
        raw_frame: Option<&RawFrame>,
        req: &PreprocessChainRequest,
        allow_fastpath: bool,
    ) -> (glow::Texture, bool) {
        let hist_req = HistoryInputRequest {
            keep_history: req.deinterlace.enabled || req.framegen.enabled,
            target_dims: TexDims::from(req.resolution),
            scan_color: req.scan_color,
            fft: req.fft.clone(),
            render_fft_spectrum: req.render_fft_spectrum,
        };
        if let Some(tex) = self.update_frame_history_and_prepare_input(gl, raw_frame, &hist_req) {
            (tex, false)
        } else if let Some(tex) = req.fallback_texture {
            self.prepare_fallback_texture_input(gl, tex, req, allow_fastpath)
        } else {
            panic!("No video texture available");
        }
    }

    fn try_hit_preprocess_cache(
        &self,
        has_raw: bool,
        req: &PreprocessChainRequest,
        current_sig: Option<PreprocessCacheSig>,
    ) -> Option<PreprocessOutput> {
        let need_spectrum = has_raw
            && req.fft.filter.is_some()
            && req.render_fft_spectrum
            && !self.cache.last_fft_spectrum_rendered;
        if need_spectrum || current_sig.is_none() || self.cache.last_preprocess_sig != current_sig {
            return None;
        }
        self.cache.last_preprocess_out
    }

    unsafe fn run_preprocess_filter_stages(
        &mut self,
        gl: &glow::Context,
        req: &PreprocessChainRequest,
        input: (glow::Texture, bool),
        curr_ts: i64,
    ) -> PreprocessOutput {
        let (input_tex, input_is_srgb) = input;
        let mut tex = if req.deinterlace.enabled {
            self.run_deinterlace_pass(gl, input_tex, req.resolution, req.deinterlace)
        } else {
            input_tex
        };
        self.cache.last_real_video_texture = Some(PreprocessOutput {
            texture: tex,
            res: req.resolution,
            input_is_srgb,
        });
        tex = self.run_framegen_pass(gl, curr_ts, req, tex);
        tex = self.run_median_pass(gl, tex, req.resolution, req.median);
        let (texture, res) = self.run_upscaler_pass(gl, req, tex, req.resolution);
        PreprocessOutput {
            texture,
            res,
            input_is_srgb,
        }
    }

    unsafe fn preprocess_video_chain(
        &mut self,
        gl: &glow::Context,
        raw_frame: Option<&RawFrame>,
        req: &PreprocessChainRequest,
    ) -> PreprocessOutput {
        let allow_fastpath = req.allow_srgb_passthrough_fastpath && !req.framegen.enabled;
        let scaler = ScalerFilter::from_u8(req.scaler_filter);
        let dst = TexDims::from((req.output_size.0 as u32, req.output_size.1 as u32));
        let eff_res = self.compute_effective_res(scaler, TexDims::from(req.resolution), dst);
        self.ensure_chain_framebuffers(gl, req, eff_res);
        let raw_ts = raw_frame.map(|f| f.captured_at);
        let current_sig = self.compute_chain_cache_sig(raw_ts, req, eff_res, allow_fastpath);
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.viewport(0, 0, req.resolution.0 as i32, req.resolution.1 as i32);
        if let Some(cached) = self.try_hit_preprocess_cache(raw_ts.is_some(), req, current_sig) {
            return cached;
        }
        self.clear_mipmap_cache();
        self.last_pixelate_key = None;
        let input = self.resolve_chain_input(gl, raw_frame, req, allow_fastpath);
        let curr_ts = raw_ts.or(req.fallback_captured_at).unwrap_or(0);
        let out = self.run_preprocess_filter_stages(gl, req, input, curr_ts);
        self.cache.last_fsr1_active = scaler == ScalerFilter::Fsr1;
        self.cache.last_preprocess_sig = current_sig;
        self.cache.last_preprocess_out = Some(out);
        out
    }

    unsafe fn capture_caller_gl_state(gl: &glow::Context) -> CallerGlState {
        let fbo = NonZero::new(gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) as u32)
            .map(glow::NativeFramebuffer);
        let vao = NonZero::new(gl.get_parameter_i32(glow::VERTEX_ARRAY_BINDING) as u32)
            .map(glow::NativeVertexArray);
        let scissor_enabled = gl.is_enabled(glow::SCISSOR_TEST);
        let mut scissor = [0i32; 4];
        if scissor_enabled {
            gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor);
            gl.disable(glow::SCISSOR_TEST);
        }
        let blend_enabled = gl.is_enabled(glow::BLEND);
        if blend_enabled {
            gl.disable(glow::BLEND);
        }
        CallerGlState {
            fbo,
            vao,
            scissor_enabled,
            scissor,
            blend_enabled,
        }
    }

    unsafe fn prepare_postprocess_targets(
        &mut self,
        gl: &glow::Context,
        output_size: (f32, f32),
        caller_fbo: Option<glow::Framebuffer>,
        effects: &PostEffectsInput,
    ) -> PostprocessTargets {
        let active = compute_postprocess_active(effects);
        let needs_post_fbo = active.cathode || active.audio_reactive || active.glass;
        let upstream_fbo = if needs_post_fbo {
            let dims = TexDims::from((output_size.0 as u32, output_size.1 as u32));
            self.setup_post_framebuffer(gl, dims);
            Some(self.buffers.post_fbos[0])
        } else {
            caller_fbo
        };
        PostprocessTargets {
            upstream_fbo,
            needs_post_fbo,
        }
    }

    fn assemble_active_overlays(
        &mut self,
        geom: OverlayBatchGeometry,
        skip_popup: bool,
    ) -> (bool, bool, bool) {
        let has_popup = !skip_popup && !self.popup_primitives.is_empty();
        let has_comments = !self.comment_primitives.is_empty();
        let has_alerts = !self.alert_primitives.is_empty();
        if !has_popup && !has_comments && !has_alerts {
            return (false, false, false);
        }
        let mut groups: [&[egui::ClippedPrimitive]; 3] = [&[], &[], &[]];
        let mut count = 0;
        if has_comments {
            groups[count] = &self.comment_primitives;
            count += 1;
        }
        if has_alerts {
            groups[count] = &self.alert_primitives;
            count += 1;
        }
        if has_popup {
            groups[count] = &self.popup_primitives;
            count += 1;
        }
        assemble_overlay_batch(&groups[..count], geom, &mut self.overlay_batch);
        (has_comments, has_alerts, has_popup)
    }

    unsafe fn render_overlays_if_active(
        &mut self,
        gl: &glow::Context,
        painter: &egui_glow::Painter,
        req: &PostprocessPresentRequest,
        target: &OverlayRenderTarget,
    ) -> (bool, bool) {
        let geom = OverlayBatchGeometry {
            widget_rect: req.widget_rect,
            output_size: req.output_size,
            clip_limit: target.clip_limit,
        };
        let (has_comments, has_alerts, has_popup) =
            self.assemble_active_overlays(geom, req.skip_popup);
        if !has_comments && !has_alerts && !has_popup {
            return (false, false);
        }
        let flushed = !self.overlay_batch.draws.is_empty();
        if flushed {
            gl.bind_framebuffer(glow::FRAMEBUFFER, target.fbo);
            gl.viewport(0, 0, req.output_size.0 as i32, req.output_size.1 as i32);
            let spec = OverlayBatchDrawSpec {
                output_size: req.output_size,
                widget_rect: req.widget_rect,
                appearance: req.appearance,
            };
            self.flush_overlay_batch_gl(gl, painter, &spec);
        }
        if has_comments {
            self.comment_primitives.clear();
        }
        if has_alerts {
            self.alert_primitives.clear();
        }
        if has_popup {
            self.popup_primitives.clear();
        }
        (flushed, flushed)
    }

    unsafe fn render_software_mouse_if_active(
        &self,
        gl: &glow::Context,
        req: &PostprocessPresentRequest,
        target: &OverlayRenderTarget,
    ) -> (bool, bool) {
        let Some(cursor_pos) = req.mouse.pos else {
            return (false, false);
        };
        let has_constraint = req.mouse.clip.is_some() || target.clip_limit.is_some();
        let effective_clip = match (req.mouse.clip, target.clip_limit) {
            (Some(a), Some(b)) => intersect_scissor_rects(a, b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if has_constraint && effective_clip.is_none() {
            return (false, false);
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, target.fbo);
        gl.viewport(0, 0, req.output_size.0 as i32, req.output_size.1 as i32);
        self.draw_software_mouse_internal(
            gl,
            &SoftwareMouseSpec {
                cursor_pos,
                output_size: req.output_size,
                appearance: req.appearance,
                ppp: req.output_size.0 / req.widget_rect.width(),
                clip_rect: effective_clip,
            },
        );
        (effective_clip.is_some(), true)
    }

    fn post_stage_fbo(
        &self,
        idx: usize,
        has_more: bool,
        caller_fbo: Option<glow::Framebuffer>,
    ) -> Option<glow::Framebuffer> {
        if has_more {
            Some(self.buffers.post_fbos[1 - idx])
        } else {
            caller_fbo
        }
    }

    unsafe fn run_cathode_stage(
        &self,
        gl: &glow::Context,
        req: &PostprocessPresentRequest,
        idx: usize,
        has_more: bool,
    ) -> usize {
        let target = CathodePassTarget {
            input_texture: self.buffers.post_textures[idx],
            output_size: req.output_size,
            resolution: req.final_input_res,
            horizontal_stretch: req.horizontal_stretch,
            time: req.time,
            target_fbo: self.post_stage_fbo(idx, has_more, req.caller.fbo),
            scissor_enabled: req.caller.scissor_enabled && !has_more,
        };
        self.draw_cathode_pass(gl, &target, req.effects.cathode.as_ref().unwrap());
        if has_more {
            1 - idx
        } else {
            idx
        }
    }

    unsafe fn run_audio_reactive_stage(
        &self,
        gl: &glow::Context,
        req: &PostprocessPresentRequest,
        idx: usize,
        has_more: bool,
    ) -> usize {
        let target = AudioReactivePassTarget {
            input_texture: self.buffers.post_textures[idx],
            output_size: req.output_size,
            resolution: req.final_input_res,
            time: req.time,
            target_fbo: self.post_stage_fbo(idx, has_more, req.caller.fbo),
            scissor_enabled: req.caller.scissor_enabled && !has_more,
        };
        self.draw_audio_reactive_pass(gl, &target, req.effects.audio_reactive.as_ref().unwrap());
        if has_more {
            1 - idx
        } else {
            idx
        }
    }

    unsafe fn run_postprocess_chain(
        &self,
        gl: &glow::Context,
        req: &PostprocessPresentRequest,
        active: PostprocessActiveFlags,
    ) {
        let mut idx: usize = 0;
        if active.cathode {
            idx = self.run_cathode_stage(gl, req, idx, active.audio_reactive || active.glass);
        }
        if active.audio_reactive {
            idx = self.run_audio_reactive_stage(gl, req, idx, active.glass);
        }
        if active.glass {
            let target = GlassPassTarget {
                input_texture: self.buffers.post_textures[idx],
                output_size: req.output_size,
                resolution: req.final_input_res,
                time: req.time,
                target_fbo: req.caller.fbo,
                scissor_enabled: req.caller.scissor_enabled,
            };
            self.draw_glass_pass(gl, &target, req.effects.glass.as_ref().unwrap());
        }
    }

    unsafe fn restore_caller_gl_state(
        gl: &glow::Context,
        caller: CallerGlState,
        blend_dirty: bool,
    ) {
        if caller.scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        } else {
            gl.disable(glow::SCISSOR_TEST);
        }
        if blend_dirty && caller.blend_enabled {
            restore_egui_blend_state(gl, true);
        }
        if caller.blend_enabled {
            gl.enable(glow::BLEND);
        } else {
            gl.disable(glow::BLEND);
        }
        gl.bind_vertex_array(caller.vao);
    }

    unsafe fn postprocess_and_present(
        &mut self,
        gl: &glow::Context,
        painter: &egui_glow::Painter,
        req: &PostprocessPresentRequest,
    ) {
        let active = compute_postprocess_active(&req.effects);
        gl.disable(glow::SCISSOR_TEST);
        let overlay_target = OverlayRenderTarget {
            fbo: if req.needs_post_fbo {
                Some(self.buffers.post_fbos[0])
            } else {
                req.caller.fbo
            },
            clip_limit: (!req.needs_post_fbo && req.caller.scissor_enabled)
                .then_some(req.caller.scissor),
        };
        let (ov_scissor, ov_blend) =
            self.render_overlays_if_active(gl, painter, req, &overlay_target);
        let (ms_scissor, ms_blend) = self.render_software_mouse_if_active(gl, req, &overlay_target);
        if req.caller.scissor_enabled && (ov_scissor || ms_scissor) {
            let s = req.caller.scissor;
            gl.scissor(s[0], s[1], s[2], s[3]);
        }
        self.run_postprocess_chain(gl, req, active);
        self.reset_mipmap_paint_flag();
        Self::restore_caller_gl_state(gl, req.caller, ov_blend || ms_blend);
    }

    unsafe fn run_pixelate_pass_if_needed(
        &mut self,
        gl: &glow::Context,
        input_tex: glow::Texture,
        input_res: (u32, u32),
    ) -> (glow::Texture, (u32, u32)) {
        let pixelate_res = pixelate_subrender_size(TexDims::from(input_res));
        let key = MipmapKey {
            texture: input_tex,
            frame_id: self.current_source_frame_id,
            res: pixelate_res,
        };
        let need_pixelate =
            self.current_source_frame_id <= 0 || self.last_pixelate_key != Some(key);
        if need_pixelate {
            gl.bind_vertex_array(Some(self.buffers.vertex_array));
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.buffers.fbos[PASS_PIXELATE]));
            gl.viewport(0, 0, pixelate_res.0 as i32, pixelate_res.1 as i32);
            gl.use_program(Some(self.programs.pixelate.prog));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
            gl.uniform_2_f32(
                Some(&self.programs.pixelate.target_res),
                pixelate_res.0 as f32,
                pixelate_res.1 as f32,
            );
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.last_pixelate_key = (self.current_source_frame_id > 0).then_some(key);
            self.clear_mipmap_cache();
        }
        (self.buffers.pass_textures[PASS_PIXELATE], pixelate_res)
    }

    unsafe fn draw_lottes_final_pass(
        &self,
        gl: &glow::Context,
        input_tex: glow::Texture,
        req: &PaintFrameRequest,
        target_fbo: Option<glow::Framebuffer>,
    ) {
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.bind_framebuffer(glow::FRAMEBUFFER, target_fbo);
        gl.viewport(0, 0, req.output_size.0 as i32, req.output_size.1 as i32);
        gl.use_program(Some(self.programs.final_pass.prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        self.programs
            .final_pass
            .apply_uniforms(gl, req.output_size, &req.params);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
    }

    unsafe fn draw_primary_passthrough(
        &self,
        gl: &glow::Context,
        req: &PaintFrameRequest,
        input: PreprocessOutput,
        target_fbo: Option<glow::Framebuffer>,
    ) {
        let pass_req = PassthroughInternalRequest {
            video_texture: input.texture,
            resolution: input.res,
            output_size: req.output_size,
            background_color: req.params.background_color,
            horizontal_stretch: req.params.horizontal_stretch,
            vibrance: req.params.vibrance,
            scaler_filter: req.params.scaler_filter,
            border_crop: req.params.border_crop,
            target_fbo,
            input_is_srgb: !req.flags.run_pixelate && input.input_is_srgb,
            ocr_projection: OcrProjection::default(),
        };
        self.draw_passthrough_internal(gl, &pass_req);
    }

    unsafe fn draw_halo_primary(
        &mut self,
        gl: &glow::Context,
        req: &PaintFrameRequest,
        input: PreprocessOutput,
        target_ctx: (Option<glow::Framebuffer>, bool),
    ) {
        let target = HaloPaintTarget {
            input_texture: input.texture,
            input_res: TexDims::from(input.res),
            output_size: req.output_size,
            scissor_enabled: target_ctx.1,
            target_fbo: target_ctx.0,
            allow_bilinear_preupscale: !req.flags.run_pixelate,
        };
        self.halo.paint(gl, target, &req.halo_params);
    }

    unsafe fn draw_beam_primary(
        &mut self,
        gl: &glow::Context,
        req: &PaintFrameRequest,
        input: PreprocessOutput,
        target_ctx: (Option<glow::Framebuffer>, bool),
    ) {
        let target = BeamPaintTarget {
            input_texture: input.texture,
            input_res: TexDims::from(input.res),
            output_size: req.output_size,
            scissor_enabled: target_ctx.1,
            target_fbo: target_ctx.0,
        };
        self.beam.paint(gl, target, &req.beam_params);
    }

    unsafe fn paint_primary_stage(
        &mut self,
        gl: &glow::Context,
        req: &PaintFrameRequest,
        input: PreprocessOutput,
        primary_ctx: (PostprocessTargets, bool),
    ) {
        let (targets, caller_scissor_enabled) = primary_ctx;
        let scissor_on = caller_scissor_enabled && !targets.needs_post_fbo;
        if req.flags.run_lottes {
            if scissor_on {
                gl.enable(glow::SCISSOR_TEST);
            }
            self.draw_lottes_final_pass(gl, input.texture, req, targets.upstream_fbo);
        } else if req.flags.run_halo {
            self.draw_halo_primary(gl, req, input, (targets.upstream_fbo, scissor_on));
        } else if req.flags.run_beam {
            self.draw_beam_primary(gl, req, input, (targets.upstream_fbo, scissor_on));
        } else {
            if scissor_on {
                gl.enable(glow::SCISSOR_TEST);
            }
            self.draw_primary_passthrough(gl, req, input, targets.upstream_fbo);
        }
    }

    fn record_last_video_state(&mut self, output: PreprocessOutput, scaler_filter: u8) {
        self.last_video_texture = Some(output.texture);
        self.last_video_texture_res = output.res;
        let is_pixelate_tex = output.texture == self.buffers.pass_textures[PASS_PIXELATE];
        self.last_video_tex_base_filter = if is_pixelate_tex
            || (!output.input_is_srgb && scaler_filter == ScalerFilter::Point as u8)
        {
            glow::NEAREST as i32
        } else {
            glow::LINEAR as i32
        };
    }

    fn build_paint_postprocess_req(
        req: &PaintFrameRequest,
        final_input_res: (u32, u32),
        effects: PostEffectsInput,
        ctx: (CallerGlState, bool),
    ) -> PostprocessPresentRequest {
        PostprocessPresentRequest {
            widget_rect: req.widget_rect,
            output_size: req.output_size,
            final_input_res,
            horizontal_stretch: req.params.horizontal_stretch,
            appearance: compute_overlay_appearance(req),
            effects,
            time: req.time,
            skip_popup: req.flags.skip_popup,
            mouse: req.mouse,
            caller: ctx.0,
            needs_post_fbo: ctx.1,
        }
    }

    unsafe fn apply_pixelate_if_enabled(
        &mut self,
        gl: &glow::Context,
        pre: PreprocessOutput,
        run_pixelate: bool,
    ) -> PreprocessOutput {
        if !run_pixelate {
            return pre;
        }
        let (texture, res) = self.run_pixelate_pass_if_needed(gl, pre.texture, pre.res);
        PreprocessOutput {
            texture,
            res,
            input_is_srgb: false,
        }
    }

    unsafe fn run_paint_preprocess(
        &mut self,
        gl: &glow::Context,
        raw_frame: Option<&RawFrame>,
        req: &PaintFrameRequest,
    ) -> (PreprocessOutput, FrameGenPaintRequest) {
        self.current_source_frame_id = raw_frame
            .map(|f| f.captured_at)
            .or(req.params.fallback_captured_at)
            .unwrap_or(0);
        let framegen = self.framegen_next_paint.take().unwrap_or_default();
        let allow_fastpath = !req.flags.run_lottes
            && !req.flags.run_halo
            && !req.flags.run_beam
            && !req.flags.run_pixelate
            && !framegen.enabled;
        let chain_req = PreprocessChainRequest::from_paint(req, framegen, allow_fastpath);
        (
            self.preprocess_video_chain(gl, raw_frame, &chain_req),
            framegen,
        )
    }

    pub fn paint(
        &mut self,
        gl: &glow::Context,
        painter: &egui_glow::Painter,
        raw_frame: Option<&RawFrame>,
        req: &PaintFrameRequest,
    ) -> RenderedArea {
        unsafe {
            let caller = Self::capture_caller_gl_state(gl);
            let (pre, framegen) = self.run_paint_preprocess(gl, raw_frame, req);
            self.handle_paint_ocr_captures(gl, req, pre, (framegen, caller.fbo));
            let final_in = self.apply_pixelate_if_enabled(gl, pre, req.flags.run_pixelate);
            self.record_last_video_state(final_in, req.params.scaler_filter);
            let effects = PostEffectsInput {
                cathode: Some(req.cathode_params.clone()),
                audio_reactive: req.audio_reactive_params.clone(),
                glass: req.glass_params.clone(),
            };
            let targets =
                self.prepare_postprocess_targets(gl, req.output_size, caller.fbo, &effects);
            self.paint_primary_stage(gl, req, final_in, (targets, caller.scissor_enabled));
            let post_req = Self::build_paint_postprocess_req(
                req,
                final_in.res,
                effects,
                (caller, targets.needs_post_fbo),
            );
            self.postprocess_and_present(gl, painter, &post_req);
            RenderedArea::fit(final_in.res, req.output_size, req.params.horizontal_stretch)
        }
    }

    unsafe fn handle_paint_ocr_captures(
        &mut self,
        gl: &glow::Context,
        req: &PaintFrameRequest,
        pre: PreprocessOutput,
        ctx: (FrameGenPaintRequest, Option<glow::Framebuffer>),
    ) {
        let (framegen, caller_fbo) = ctx;
        let use_real_video = framegen.enabled && framegen.show_interpolated;
        let ocr_projection = compute_ocr_projection(req);
        self.poll_async_ocr_readback(gl);
        let async_spec = AsyncOcrCaptureSpec {
            source: pre,
            use_real_video,
            run_pixelate: req.flags.run_pixelate,
            source_area: None,
            output_size: req.output_size,
            horizontal_stretch: req.params.horizontal_stretch,
            scaler_filter: req.params.scaler_filter,
            border_crop: req.params.border_crop,
            ocr_projection,
            disable_scissor_before_draw: false,
            restore_fbo: caller_fbo,
        };
        self.capture_ocr_async_if_requested(gl, &async_spec);
        let sync_spec = SyncOcrCaptureSpec {
            source: pre,
            use_real_video,
            run_pixelate: req.flags.run_pixelate,
            output_size: req.output_size,
            horizontal_stretch: req.params.horizontal_stretch,
            scaler_filter: req.params.scaler_filter,
            border_crop: req.params.border_crop,
            ocr_projection,
            restore_fbo: caller_fbo,
        };
        self.capture_ocr_sync_in_paint(gl, &sync_spec);
    }

    fn build_passthrough_postprocess_req(
        req: &PassthroughDrawRequest,
        final_input_res: (u32, u32),
        caller: CallerGlState,
        needs_post_fbo: bool,
    ) -> PostprocessPresentRequest {
        PostprocessPresentRequest {
            widget_rect: req.widget_rect,
            output_size: req.output_size,
            final_input_res,
            horizontal_stretch: req.horizontal_stretch,
            appearance: OverlayCrtAppearance::default(),
            effects: req.post_effects.clone(),
            time: req.time,
            skip_popup: req.skip_popup,
            mouse: req.mouse,
            caller,
            needs_post_fbo,
        }
    }

    unsafe fn run_passthrough_preprocess(
        &mut self,
        gl: &glow::Context,
        raw_frame: Option<&RawFrame>,
        req: &PassthroughDrawRequest,
    ) -> (PreprocessOutput, FrameGenPaintRequest) {
        let fallback_ts = self.fallback_captured_at_next_paint.take();
        let framegen = self.framegen_next_paint.take().unwrap_or_default();
        let render_fft = std::mem::take(&mut self.render_fft_spectrum_next_paint);
        self.current_source_frame_id = raw_frame
            .map(|f| f.captured_at)
            .or(fallback_ts)
            .unwrap_or(0);
        let chain_req =
            PreprocessChainRequest::from_passthrough(req, fallback_ts, framegen, render_fft);
        let pre = self.preprocess_video_chain(gl, raw_frame, &chain_req);
        self.record_last_video_state(pre, req.scaler_filter);
        (pre, framegen)
    }

    pub fn draw_passthrough(
        &mut self,
        gl: &glow::Context,
        painter: &egui_glow::Painter,
        raw_frame: Option<&RawFrame>,
        req: &PassthroughDrawRequest,
    ) -> RenderedArea {
        unsafe {
            let caller = Self::capture_caller_gl_state(gl);
            let (pre, framegen) = self.run_passthrough_preprocess(gl, raw_frame, req);
            let targets = self.prepare_postprocess_targets(
                gl,
                req.output_size,
                caller.fbo,
                &req.post_effects,
            );
            if caller.scissor_enabled && !targets.needs_post_fbo {
                gl.enable(glow::SCISSOR_TEST);
            }
            let pass_req =
                PassthroughInternalRequest::from_passthrough(req, pre, targets.upstream_fbo);
            let rendered_area = self.draw_passthrough_internal(gl, &pass_req);
            self.handle_passthrough_ocr(
                gl,
                req,
                pre,
                (rendered_area, framegen, caller.scissor_enabled, targets),
            );
            let post_req = Self::build_passthrough_postprocess_req(
                req,
                pre.res,
                caller,
                targets.needs_post_fbo,
            );
            self.postprocess_and_present(gl, painter, &post_req);
            rendered_area
        }
    }

    unsafe fn handle_passthrough_ocr(
        &mut self,
        gl: &glow::Context,
        req: &PassthroughDrawRequest,
        pre: PreprocessOutput,
        ctx: (RenderedArea, FrameGenPaintRequest, bool, PostprocessTargets),
    ) {
        let (rendered_area, framegen, scissor_enabled, targets) = ctx;
        self.poll_async_ocr_readback(gl);
        let async_spec = AsyncOcrCaptureSpec {
            source: pre,
            use_real_video: framegen.enabled && framegen.show_interpolated,
            run_pixelate: false,
            source_area: Some(rendered_area),
            output_size: req.output_size,
            horizontal_stretch: req.horizontal_stretch,
            scaler_filter: req.scaler_filter,
            border_crop: req.border_crop,
            ocr_projection: OcrProjection::default(),
            disable_scissor_before_draw: scissor_enabled && !targets.needs_post_fbo,
            restore_fbo: targets.upstream_fbo,
        };
        self.capture_ocr_async_if_requested(gl, &async_spec);
        if self.capture_ocr_next_paint {
            self.capture_ocr_next_paint = false;
            self.last_ocr_capture = read_framebuffer_pixels_raw(gl, rendered_area);
        }
    }

    unsafe fn draw_passthrough_internal(
        &self,
        gl: &glow::Context,
        req: &PassthroughInternalRequest,
    ) -> RenderedArea {
        let prog = &self.programs.passthrough;
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.bind_framebuffer(glow::FRAMEBUFFER, req.target_fbo);
        gl.viewport(0, 0, req.output_size.0 as i32, req.output_size.1 as i32);
        gl.use_program(Some(prog.prog));
        gl.uniform_1_f32(
            Some(&prog.image_aspect),
            req.resolution.0 as f32 / req.resolution.1 as f32,
        );
        gl.uniform_2_f32(
            Some(&prog.ocr_warp),
            req.ocr_projection.warp[0],
            req.ocr_projection.warp[1],
        );
        gl.uniform_1_f32(Some(&prog.ocr_zoom), req.ocr_projection.zoom);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(req.video_texture));
        gl.uniform_1_i32(prog.input_is_srgb.as_ref(), i32::from(req.input_is_srgb));
        gl.uniform_2_f32(Some(&prog.output_res), req.output_size.0, req.output_size.1);
        let bg = req.background_color;
        gl.uniform_3_f32(Some(&prog.background_color), bg[0], bg[1], bg[2]);
        gl.uniform_1_f32(Some(&prog.horizontal_stretch), req.horizontal_stretch);
        gl.uniform_1_f32(Some(&prog.vibrance), req.vibrance);
        gl.uniform_1_i32(Some(&prog.scaler_filter), req.scaler_filter as i32);
        let bc = req.border_crop;
        gl.uniform_4_f32(Some(&prog.border_crop), bc[0], bc[1], bc[2], bc[3]);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        RenderedArea::fit(req.resolution, req.output_size, req.horizontal_stretch)
    }

    unsafe fn draw_cathode_pass(
        &self,
        gl: &glow::Context,
        target: &CathodePassTarget,
        cp: &CathodeInterferenceShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, target.target_fbo);
        gl.viewport(
            0,
            0,
            target.output_size.0 as i32,
            target.output_size.1 as i32,
        );
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.use_program(Some(self.programs.cathode.prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(target.input_texture));
        self.programs.cathode.apply_uniforms(gl, target, cp);
        if target.scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
    }

    unsafe fn draw_audio_reactive_pass(
        &self,
        gl: &glow::Context,
        target: &AudioReactivePassTarget,
        params: &AudioReactiveShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, target.target_fbo);
        gl.viewport(
            0,
            0,
            target.output_size.0 as i32,
            target.output_size.1 as i32,
        );
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.use_program(Some(self.programs.audio_reactive.prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(target.input_texture));
        self.programs
            .audio_reactive
            .apply_geo_uniforms(gl, target, params);
        self.programs
            .audio_reactive
            .apply_signal_uniforms(gl, params);
        if target.scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
    }

    unsafe fn draw_glass_pass(
        &self,
        gl: &glow::Context,
        target: &GlassPassTarget,
        params: &GlassShaderParams,
    ) {
        gl.bind_framebuffer(glow::FRAMEBUFFER, target.target_fbo);
        gl.viewport(
            0,
            0,
            target.output_size.0 as i32,
            target.output_size.1 as i32,
        );
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.use_program(Some(self.programs.crt_glass.prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(target.input_texture));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(
            glow::TEXTURE_2D,
            Some(self.programs.crt_glass.silhouette_texture),
        );
        self.programs.crt_glass.apply_uniforms(gl, target, params);
        if target.scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
    }

    unsafe fn setup_overlay_batch_state(&self, gl: &glow::Context, spec: &OverlayBatchDrawSpec) {
        let ov = &self.programs.overlay;
        gl.enable(glow::BLEND);
        gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        gl.enable(glow::SCISSOR_TEST);
        gl.use_program(Some(ov.prog));
        gl.uniform_2_f32(
            ov.screen_size.as_ref(),
            spec.widget_rect.width(),
            spec.widget_rect.height(),
        );
        gl.uniform_2_f32(
            ov.offset.as_ref(),
            spec.widget_rect.min.x,
            spec.widget_rect.min.y,
        );
        gl.uniform_1_i32(ov.sampler.as_ref(), 0);
        gl.uniform_1_f32(ov.shadow_mask.as_ref(), spec.appearance.shadow_mask);
        gl.uniform_1_f32(
            ov.scanline_strength.as_ref(),
            spec.appearance.scanline_strength,
        );
        let scanline_freq = (spec.output_size.1 / 240.0).max(2.0);
        gl.uniform_1_f32(ov.scanline_freq.as_ref(), scanline_freq);
        gl.uniform_1_f32(ov.brightboost.as_ref(), spec.appearance.brightboost);
        gl.bind_vertex_array(Some(ov.vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(ov.vbo));
        gl.buffer_data_u8_slice(
            glow::ARRAY_BUFFER,
            bytemuck::cast_slice(&self.overlay_batch.vertices),
            glow::STREAM_DRAW,
        );
        gl.buffer_data_u8_slice(
            glow::ELEMENT_ARRAY_BUFFER,
            bytemuck::cast_slice(&self.overlay_batch.indices),
            glow::STREAM_DRAW,
        );
    }

    unsafe fn draw_overlay_cmd(
        gl: &glow::Context,
        painter: &egui_glow::Painter,
        cmd: OverlayDrawCmd,
        last_state: &mut (Option<egui::TextureId>, Option<[i32; 4]>),
    ) {
        let Some(texture) = painter.texture(cmd.texture_id) else {
            return;
        };
        if last_state.1 != Some(cmd.scissor) {
            let s = cmd.scissor;
            gl.scissor(s[0], s[1], s[2], s[3]);
            last_state.1 = Some(cmd.scissor);
        }
        if last_state.0 != Some(cmd.texture_id) {
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            last_state.0 = Some(cmd.texture_id);
        }
        gl.draw_elements(
            glow::TRIANGLES,
            cmd.index_count,
            glow::UNSIGNED_INT,
            (cmd.first_index * std::mem::size_of::<u32>()) as i32,
        );
    }

    unsafe fn flush_overlay_batch_gl(
        &self,
        gl: &glow::Context,
        painter: &egui_glow::Painter,
        spec: &OverlayBatchDrawSpec,
    ) {
        if self.overlay_batch.draws.is_empty() {
            return;
        }
        self.setup_overlay_batch_state(gl, spec);
        gl.active_texture(glow::TEXTURE0);
        let mut last_state = (None, None);
        for &cmd in &self.overlay_batch.draws {
            Self::draw_overlay_cmd(gl, painter, cmd, &mut last_state);
        }
        // Unbind VAO BEFORE unbinding buffers so `overlay.vao` retains its `ELEMENT_ARRAY_BUFFER`.
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::BLEND);
    }

    unsafe fn draw_software_mouse_internal(&self, gl: &glow::Context, spec: &SoftwareMouseSpec) {
        if let Some([cx, cy, cw, ch]) = spec.clip_rect {
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(cx, cy, cw, ch);
        } else {
            gl.disable(glow::SCISSOR_TEST);
        }
        gl.enable(glow::BLEND);
        gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
        let mouse = &self.programs.retro_mouse;
        gl.use_program(Some(mouse.prog));
        mouse.apply_uniforms(gl, spec);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(mouse.texture));
        gl.bind_vertex_array(Some(self.buffers.vertex_array));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.bind_vertex_array(None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::BLEND);
    }

    unsafe fn bind_mipmapped_video_texture(
        &self,
        gl: &glow::Context,
        unit: u32,
        fallback_res: (u32, u32),
    ) {
        gl.active_texture(unit);
        let video_tex = self
            .last_video_texture
            .unwrap_or(self.buffers.pass_textures[PASS_INPUT]);
        let video_res = if self.last_video_texture_res.0 > 0 {
            self.last_video_texture_res
        } else {
            fallback_res
        };
        gl.bind_texture(glow::TEXTURE_2D, Some(video_tex));
        let mut tracking = self.mipmap_tracking.get();
        let input = MipmapCheckInput {
            texture: video_tex,
            source_frame_id: self.current_source_frame_id,
            res: video_res,
        };
        if check_and_record_mipmap(&mut tracking, input) {
            gl.generate_mipmap(glow::TEXTURE_2D);
        }
        self.mipmap_tracking.set(tracking);
        let min_f = glow::LINEAR_MIPMAP_LINEAR as i32;
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, min_f);
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
    }

    unsafe fn restore_video_texture_filter(&self, gl: &glow::Context) {
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            self.last_video_tex_base_filter,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            self.last_video_tex_base_filter,
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
    }

    pub fn draw_retro_frame(&self, gl: &glow::Context, req: &RetroFrameRequest) {
        unsafe {
            let blend_enabled = gl.is_enabled(glow::BLEND);
            gl.enable(glow::BLEND);
            gl.blend_func_separate(
                glow::SRC_ALPHA,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ZERO,
                glow::ONE,
            );
            gl.bind_vertex_array(Some(self.buffers.vertex_array));
            gl.viewport(0, 0, req.output_size.0 as i32, req.output_size.1 as i32);
            gl.use_program(Some(self.programs.retro_frame.prog));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(
                glow::TEXTURE_2D,
                Some(self.programs.retro_frame.bezel_texture),
            );
            self.bind_mipmapped_video_texture(gl, glow::TEXTURE1, req.resolution);
            self.programs.retro_frame.apply_uniforms(gl, req);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.restore_video_texture_filter(gl);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.use_program(None);
            restore_egui_blend_state(gl, blend_enabled);
            gl.bind_vertex_array(None);
        }
    }

    pub fn draw_night_mode_glow(&self, gl: &glow::Context, req: &NightGlowRequest) {
        if req.glow_intensity <= 0.001 {
            return;
        }
        unsafe {
            let blend_enabled = gl.is_enabled(glow::BLEND);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE);
            gl.bind_vertex_array(Some(self.buffers.vertex_array));
            gl.viewport(0, 0, req.output_size.0 as i32, req.output_size.1 as i32);
            gl.use_program(Some(self.programs.night_glow.prog));
            self.bind_mipmapped_video_texture(gl, glow::TEXTURE0, req.resolution);
            self.programs.night_glow.apply_uniforms(gl, req);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.restore_video_texture_filter(gl);
            gl.use_program(None);
            restore_egui_blend_state(gl, blend_enabled);
            gl.bind_vertex_array(None);
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            self.programs.destroy(gl);
            self.anime4k_small.destroy(gl);
            self.anime4k_medium.destroy(gl);
            self.anime4k_large.destroy(gl);
            self.fsr1.destroy(gl);
            self.framegen.destroy(gl);
            self.halo.destroy(gl);
            self.beam.destroy(gl);
            if let Some(pending) = &self.ocr_pending_readback {
                gl.delete_sync(pending.fence);
            }
            self.buffers.destroy(gl);
        }
    }

    unsafe fn configure_pass_target(
        &self,
        gl: &glow::Context,
        pass_idx: usize,
        dims: TexDims,
        filter_mode: i32,
    ) {
        let tex = self.buffers.pass_textures[pass_idx];
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            intermediate_texture_internal_format(pass_idx) as i32,
            dims.width as i32,
            dims.height as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            None,
        );
        let pass_filter = if pass_idx == PASS_PIXELATE {
            glow::NEAREST
        } else {
            filter_mode as u32
        };
        configure_tex_2d_sampling(gl, pass_filter);
        bind_fbo_color_texture(gl, self.buffers.fbos[pass_idx], tex);
    }

    fn setup_framebuffers(&mut self, gl: &glow::Context, spec: FramebufferSetupSpec) {
        let scaler = ScalerFilter::from_u8(spec.scaler_filter);
        let effective = self.compute_effective_res(scaler, spec.source, spec.target);
        let filter_mode = scaler_base_filter(spec.scaler_filter);
        unsafe {
            for i in 0..self.buffers.pass_textures.len() {
                let dims = TexDims::from(pass_texture_dimensions(
                    i,
                    spec.source.as_tuple(),
                    effective,
                ));
                self.configure_pass_target(gl, i, dims, filter_mode);
            }
            for texture in self.buffers.yuv_planes {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                configure_tex_2d_sampling(gl, filter_mode as u32);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.cache.reset_history_and_input();
            self.cache.last_source_kind = None;
            self.clear_mipmap_cache();
            self.last_pixelate_key = None;
        }
    }
}

#[cfg(test)]
use crate::software_gl;

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_gl_arc(egl: &software_gl::SoftwareGl) -> Arc<glow::Context> {
        Arc::from(egl.context())
    }

    #[test]
    #[ignore = "opt-in Mesa software EGL readback; set LIBGL_ALWAYS_SOFTWARE=1 EGL_PLATFORM=surfaceless"]
    fn clean_ocr_capture_matches_crt_display_geometry() {
        let egl = software_gl::SoftwareGl::new(1280, 801);
        let gl = make_test_gl_arc(&egl);
        println!("GL renderer: {}", unsafe {
            gl.get_parameter_string(glow::RENDERER)
        });
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);
        for (source_width, source_height) in
            [(1280u32, 800u32), (1280, 720), (1920, 1080), (301, 241)]
        {
            let marker_x = source_width * 9 / 10;
            let marker_y = source_height * 4 / 5;
            let mut pixels = vec![0u8; (source_width * source_height * 4) as usize];
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            // A colored marker near the edge exposes the old 5-6px curvature error.
            for y in marker_y - 8..marker_y + 8 {
                for x in marker_x - 8..marker_x + 8 {
                    let i = ((y * source_width + x) * 4) as usize;
                    pixels[i] = 255;
                }
            }
            let mut frame = RawFrame {
                captured_at: 1,
                rate: crate::replay::config::Rate { num: 60, den: 1 },
                width: source_width,
                height: source_height,
                data: pixels,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            };
            let params = ShaderParams {
                shadow_mask: 0.0,
                bloom_amount: 0.0,
                ..Default::default()
            };
            let cathode = CathodeInterferenceShaderParams::default();
            fn marker(pixels: &[u8], width: u32, height: u32) -> (f64, f64) {
                let mut sum = (0.0, 0.0, 0.0);
                for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
                    if p[0] as i32 > p[1] as i32 * 2 + 16 && p[0] as i32 > p[2] as i32 * 2 + 16 {
                        let weight = p[0] as f64;
                        sum.0 += ((i as u32 % width) as f64 + 0.5) * weight;
                        sum.1 += (height as f64 - (i as u32 / width) as f64 - 0.5) * weight;
                        sum.2 += weight;
                    }
                }
                assert!(sum.2 > 100.0, "Missing marker in readback");
                (sum.0 / sum.2, sum.1 / sum.2)
            }
            for (name, lottes, halo, beam, curvature, zoom, pixelate) in [
                ("Lottes", true, false, false, true, 100.0, false),
                ("Halo", false, true, false, true, 100.0, false),
                ("Halo zoom", false, true, false, true, 95.0, false),
                ("Halo zoom flat", false, true, false, false, 95.0, false),
                ("Beam", false, false, true, false, 100.0, false),
                ("Beam curved zoom", false, false, true, true, 95.0, false),
                (
                    "Off after capture",
                    false,
                    false,
                    false,
                    false,
                    100.0,
                    false,
                ),
                (
                    "Pixelate after capture",
                    false,
                    false,
                    false,
                    false,
                    100.0,
                    true,
                ),
            ] {
                frame.captured_at += 1;
                let halo_params = HaloShaderParams {
                    curvature,
                    halo_zoom: zoom,
                    shadow_mask: 0.0,
                    bloom: 0.0,
                    glow: 0.0,
                    halation: 0.0,
                    halo_intensity: 0.0,
                    ..Default::default()
                };
                let output = (1280.0, 801.0);
                let beam_params = BeamShaderParams {
                    frames_per_hz: 1.0,
                    scan_direction: 0,
                    lcd_anti_retention: false,
                    curvature,
                    screen_scale: zoom,
                    shadow_mask: 0.0,
                    scanline_strength: 0.0,
                    halation: 0.0,
                    ..Default::default()
                };
                renderer.capture_ocr_next_paint = true;
                let area = renderer.paint(
                    &gl,
                    &painter,
                    Some(&frame),
                    &PaintFrameRequest {
                        widget_rect: egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(output.0, output.1),
                        ),
                        fallback_texture: None,
                        resolution: (source_width, source_height),
                        output_size: output,
                        params: params.clone(),
                        halo_params: halo_params.clone(),
                        beam_params: beam_params.clone(),
                        cathode_params: cathode.clone(),
                        audio_reactive_params: None,
                        glass_params: None,
                        time: 0.0,
                        flags: PaintPipelineFlags {
                            run_pixelate: pixelate,
                            run_lottes: lottes,
                            run_halo: halo,
                            run_beam: beam,
                            skip_popup: false,
                        },
                        fft: FftFilterRequest::default(),
                        mouse: SoftwareMouseOverlay::default(),
                    },
                );
                let (clean, w, h) = renderer.last_ocr_capture.take().expect("OCR capture");
                assert_eq!(
                    (w, h),
                    (area.width, area.height),
                    "Capture/display fit differs for {name}"
                );
                let (display, dw, dh) = read_framebuffer_pixels_raw(&gl, area).unwrap();
                let a = marker(&clean, w, h);
                let b = marker(&display, dw, dh);
                println!("{source_width}x{source_height} {name}: clean={a:?} display={b:?}");
                assert!(
                    (a.0 - b.0).abs() < 1.0 && (a.1 - b.1).abs() < 1.0,
                    "{name}: misaligned OCR"
                );
                if !lottes && !halo && !(beam && (curvature || zoom != 100.0)) {
                    let fitted = if pixelate {
                        super::super::geometry::pixelate_size((source_width, source_height))
                    } else {
                        (source_width, source_height)
                    };
                    let aspect = fitted.0 as f64 / fitted.1 as f64;
                    let image_width = (output.0 as f64).min(output.1 as f64 * aspect);
                    let image_height = (output.1 as f64).min(output.0 as f64 / aspect);
                    let expected_x = (output.0 as f64 - image_width) * 0.5
                        + marker_x as f64 / source_width as f64 * image_width
                        - area.x as f64;
                    let expected_y = (output.1 as f64 - image_height) * 0.5
                        + marker_y as f64 / source_height as f64 * image_height
                        - area.top(output.1 as u32) as f64;
                    assert!(
                        (a.0 - expected_x).abs() < 1.0 && (a.1 - expected_y).abs() < 1.0,
                        "Leaked OCR warp/zoom"
                    );
                }
                assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR, "{name}");
            }
        }
        renderer.destroy(&gl);
        painter.destroy();
    }

    #[test]
    #[ignore = "opt-in Mesa software EGL readback; set LIBGL_ALWAYS_SOFTWARE=1 EGL_PLATFORM=surfaceless"]
    fn beam_crt_steady_state_capture_matches_subframe_average_without_disturbing_ring_buffer() {
        let egl = software_gl::SoftwareGl::new(640, 480);
        let gl = make_test_gl_arc(&egl);
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);

        let mut pixels = vec![0u8; 640 * 480 * 4];
        for p in pixels.as_chunks_mut::<4>().0 {
            p[0] = 200;
            p[1] = 200;
            p[2] = 200;
            p[3] = 255;
        }
        let frame = RawFrame {
            captured_at: 1,
            rate: crate::replay::config::Rate { num: 60, den: 1 },
            width: 640,
            height: 480,
            data: pixels,
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };
        let params = ShaderParams::default();
        let halo_params = HaloShaderParams::default();
        let cathode = CathodeInterferenceShaderParams::default();
        let output = (640.0, 480.0);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(output.0, output.1));
        let top_row_idx = (420 * 640 + 320) * 4;
        let bot_row_idx = (60 * 640 + 320) * 4;

        for gain_vs_blur in [0.75f32, 0.45f32] {
            let gamma = 2.4f32;
            let live_beam = BeamShaderParams {
                frames_per_hz: 2.0,
                gamma,
                gain_vs_blur,
                scan_direction: 1,
                lcd_anti_retention: false,
                curvature: false,
                corner_size: 0.0,
                ..Default::default()
            };
            let capture_beam = live_beam.as_steady_state_capture();
            let make_beam_req = |beam_p: &BeamShaderParams| PaintFrameRequest {
                widget_rect: rect,
                fallback_texture: None,
                resolution: (640, 480),
                output_size: output,
                params: params.clone(),
                halo_params: halo_params.clone(),
                beam_params: beam_p.clone(),
                cathode_params: cathode.clone(),
                audio_reactive_params: None,
                glass_params: None,
                time: 0.0,
                flags: PaintPipelineFlags {
                    run_beam: true,
                    ..Default::default()
                },
                fft: FftFilterRequest::default(),
                mouse: SoftwareMouseOverlay::default(),
            };

            // Subframe 0 (top half illuminated)
            let mut sub0_beam = live_beam.clone();
            sub0_beam.i_frame_override = Some(0);
            let area0 = renderer.paint(&gl, &painter, Some(&frame), &make_beam_req(&sub0_beam));
            let (sub0, _, _) = read_framebuffer_pixels_raw(&gl, area0).unwrap();

            // Mid-sweep one-shot steady-state screenshot capture (`as_steady_state_capture`)
            let area_cap =
                renderer.paint(&gl, &painter, Some(&frame), &make_beam_req(&capture_beam));
            let (cap_px, _, _) = read_framebuffer_pixels_raw(&gl, area_cap).unwrap();

            // Subframe 1 immediately after screenshot capture (bottom half must still illuminate cleanly)
            let mut sub1_beam = live_beam.clone();
            sub1_beam.i_frame_override = Some(1);
            let area1 = renderer.paint(&gl, &painter, Some(&frame), &make_beam_req(&sub1_beam));
            let (sub1, _, _) = read_framebuffer_pixels_raw(&gl, area1).unwrap();
            assert!(
                sub1[bot_row_idx] > sub1[top_row_idx],
                "Live subframe 1 after one-shot capture must still illuminate bottom half (bot={}, top={})",
                sub1[bot_row_idx],
                sub1[top_row_idx]
            );

            let srgb_to_linear = |c: f32| -> f32 {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(gamma)
                }
            };
            let linear_to_srgb = |c: f32| -> f32 {
                if c <= 0.0031308 {
                    c * 12.92
                } else {
                    1.055 * c.powf(1.0 / gamma) - 0.055
                }
            };

            // Average over a 16x16 patch in top & bottom halves to average out fine scanline/mask phase
            let avg_patch_linear = |buf: &[u8], center_y: usize| -> f32 {
                let mut sum = 0.0f32;
                let mut count = 0.0f32;
                for dy in 0..16 {
                    for dx in 0..16 {
                        let idx = ((center_y + dy) * 640 + (312 + dx)) * 4;
                        let r = srgb_to_linear(buf[idx] as f32 / 255.0);
                        let g = srgb_to_linear(buf[idx + 1] as f32 / 255.0);
                        let b = srgb_to_linear(buf[idx + 2] as f32 / 255.0);
                        sum += (r + g + b) / 3.0;
                        count += 1.0;
                    }
                }
                sum / count
            };

            let cap_top_lin = avg_patch_linear(&cap_px, 412);
            let cap_bot_lin = avg_patch_linear(&cap_px, 52);
            assert!(
                (cap_top_lin - cap_bot_lin).abs() < 0.01,
                "Steady-state capture must have uniform top/bottom brightness: top={cap_top_lin:.4}, bot={cap_bot_lin:.4}"
            );

            let live_talbot_top_lin =
                0.5 * (avg_patch_linear(&sub0, 412) + avg_patch_linear(&sub1, 412));
            let live_talbot_srgb = linear_to_srgb(live_talbot_top_lin) * 255.0;
            let cap_srgb = linear_to_srgb(cap_top_lin) * 255.0;
            assert!(
                (cap_srgb - live_talbot_srgb).abs() <= 1.5,
                "Steady-state Beam capture ({cap_srgb:.1}) must match Talbot-Plateau perceived brightness ({live_talbot_srgb:.1}) for gain_vs_blur={gain_vs_blur}"
            );
        }

        renderer.destroy(&gl);
        painter.destroy();
    }

    #[test]
    #[ignore = "opt-in Mesa software EGL readback; set LIBGL_ALWAYS_SOFTWARE=1 EGL_PLATFORM=surfaceless"]
    fn beam_crt_sweeps_top_then_bottom_across_subframes() {
        let egl = software_gl::SoftwareGl::new(640, 480);
        let gl = make_test_gl_arc(&egl);
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);

        let mut pixels = vec![0u8; 640 * 480 * 4];
        for p in pixels.as_chunks_mut::<4>().0 {
            p[0] = 200;
            p[1] = 200;
            p[2] = 200;
            p[3] = 255;
        }
        let frame = RawFrame {
            captured_at: 1,
            rate: crate::replay::config::Rate { num: 60, den: 1 },
            width: 640,
            height: 480,
            data: pixels,
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };
        let params = ShaderParams::default();
        let halo_params = HaloShaderParams::default();
        let beam_params = BeamShaderParams {
            frames_per_hz: 2.0,
            scan_direction: 1, // Top to Bottom
            lcd_anti_retention: false,
            ..Default::default()
        };
        let cathode = CathodeInterferenceShaderParams::default();
        let output = (640.0, 480.0);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(output.0, output.1));
        let beam_req = PaintFrameRequest {
            widget_rect: rect,
            fallback_texture: None,
            resolution: (640, 480),
            output_size: output,
            params: params.clone(),
            halo_params: halo_params.clone(),
            beam_params: beam_params.clone(),
            cathode_params: cathode.clone(),
            audio_reactive_params: None,
            glass_params: None,
            time: 0.0,
            flags: PaintPipelineFlags {
                run_beam: true,
                ..Default::default()
            },
            fft: FftFilterRequest::default(),
            mouse: SoftwareMouseOverlay::default(),
        };

        // Subframe 0: crtRasterPos = 0.0 -> top half illuminated
        let area0 = renderer.paint(&gl, &painter, Some(&frame), &beam_req);
        let (sub0, _, _) = read_framebuffer_pixels_raw(&gl, area0).unwrap();
        // OpenGL read_pixels y=0 is bottom, y=479 is top
        let top_row_idx = (420 * 640 + 320) * 4;
        let bot_row_idx = (60 * 640 + 320) * 4;
        assert!(
            sub0[top_row_idx] > 150,
            "Subframe 0 top half should be bright, got {}",
            sub0[top_row_idx]
        );
        assert!(
            sub0[bot_row_idx] < sub0[top_row_idx],
            "Subframe 0 bottom half ({}) should be dimmer than top half ({})",
            sub0[bot_row_idx],
            sub0[top_row_idx]
        );

        // Subframe 1: crtRasterPos = 0.5 -> bottom half illuminated
        let area1 = renderer.paint(&gl, &painter, Some(&frame), &beam_req);
        let (sub1, _, _) = read_framebuffer_pixels_raw(&gl, area1).unwrap();
        assert!(
            sub1[bot_row_idx] > 120,
            "Subframe 1 bottom half should be bright, got {}",
            sub1[bot_row_idx]
        );
        assert!(
            sub1[top_row_idx] < sub1[bot_row_idx],
            "Subframe 1 top half ({}) should be dimmer than bottom half ({})",
            sub1[top_row_idx],
            sub1[bot_row_idx]
        );

        // Subframe 2 (Cycle 1, crtRasterPos = 0.0): supply a brand new GREEN source frame
        // and verify zero-latency ring-buffer latching on integer frames_per_hz = 2.0!
        let mut green_pixels = vec![0u8; 640 * 480 * 4];
        for p in green_pixels.as_chunks_mut::<4>().0 {
            p[0] = 0;
            p[1] = 220;
            p[2] = 0;
            p[3] = 255;
        }
        let green_frame = RawFrame {
            captured_at: 2,
            rate: crate::replay::config::Rate { num: 60, den: 1 },
            width: 640,
            height: 480,
            data: green_pixels,
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };
        let area2 = renderer.paint(&gl, &painter, Some(&green_frame), &beam_req);
        let (sub2, _, _) = read_framebuffer_pixels_raw(&gl, area2).unwrap();
        assert!(
            sub2[top_row_idx + 1] > 160 && sub2[top_row_idx] < 20,
            "Subframe 2 top half must immediately display the new green frame without 1-cycle lag: R={}, G={}",
            sub2[top_row_idx],
            sub2[top_row_idx + 1]
        );

        // Now turn the CRT shader completely OFF (`draw_passthrough`) and render the same frame
        // across repeated UI repaints after unbinding VAO and clearing the default FBO to black.
        for repaint_idx in 0..2 {
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                gl.clear_color(0.0, 0.0, 0.0, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
                gl.bind_vertex_array(None);
            }
            let pass_area = renderer.draw_passthrough(
                &gl,
                &painter,
                Some(&green_frame),
                &PassthroughDrawRequest {
                    widget_rect: rect,
                    fallback_texture: None,
                    resolution: (640, 480),
                    output_size: output,
                    background_color: [0.0, 0.0, 0.0],
                    horizontal_stretch: 1.0,
                    vibrance: 0.0,
                    scaler_filter: 0,
                    fsr1_sharpness: crate::video::gpu::DEFAULT_FSR1_SHARPNESS,
                    border_crop: [0.0, 0.0, 0.0, 0.0],
                    scan_color: ScanColorAdjustments::default(),
                    deinterlace: DeinterlaceSettings::default(),
                    median: MedianSettings::default(),
                    fft: FftFilterRequest::default(),
                    post_effects: PostEffectsInput::default(),
                    time: 0.0,
                    mouse: SoftwareMouseOverlay::default(),
                    skip_popup: false,
                },
            );
            let (pass_pixels, _, _) = read_framebuffer_pixels_raw(&gl, pass_area).unwrap();
            assert!(
                pass_pixels[top_row_idx + 1] > 160 && pass_pixels[bot_row_idx + 1] > 160,
                "Passthrough repaint {} must not go black when CRT shader is off! top G={}, bot G={}",
                repaint_idx,
                pass_pixels[top_row_idx + 1],
                pass_pixels[bot_row_idx + 1]
            );
        }

        renderer.destroy(&gl);
        painter.destroy();
    }

    #[test]
    fn linear_prepasses_use_high_precision_targets() {
        assert_eq!(NUM_INTERMEDIATE_PASSES, 6);
        assert_eq!(
            intermediate_texture_internal_format(PASS_HIST_1),
            glow::RGBA16F
        );
        assert_eq!(
            intermediate_texture_internal_format(PASS_DEINTERLACE),
            glow::RGBA16F
        );
        assert_eq!(
            intermediate_texture_internal_format(PASS_HIST_2),
            glow::RGBA16F
        );
        assert_eq!(
            intermediate_texture_internal_format(PASS_PIXELATE),
            glow::RGBA16F
        );
        assert_eq!(
            intermediate_texture_internal_format(PASS_MEDIAN),
            glow::RGBA16F
        );
        assert_eq!(
            intermediate_texture_internal_format(PASS_INPUT),
            glow::RGBA16F
        );
    }

    #[test]
    fn pixelate_pass_uses_low_scale_surface() {
        assert_eq!(
            pixelate_subrender_size(TexDims::from((1920, 1080))),
            (854, 480)
        );
        assert_eq!(
            pixelate_subrender_size(TexDims::from((1280, 720))),
            (854, 480)
        );
        assert_eq!(
            pixelate_subrender_size(TexDims::from((640, 480))),
            (640, 480)
        );
        assert_eq!(
            pixelate_subrender_size(TexDims::from((320, 240))),
            (320, 240)
        );
    }

    #[test]
    fn pass_dimensions_preserve_pipeline_surfaces() {
        let source_size = (720, 480);
        let effective_size = (1440, 960);

        assert_eq!(
            pass_texture_dimensions(PASS_HIST_1, source_size, effective_size),
            source_size
        );
        assert_eq!(
            pass_texture_dimensions(PASS_DEINTERLACE, source_size, effective_size),
            source_size
        );
        assert_eq!(
            pass_texture_dimensions(PASS_HIST_2, source_size, effective_size),
            source_size
        );
        assert_eq!(
            pass_texture_dimensions(PASS_PIXELATE, source_size, effective_size),
            (720, 480)
        );
        assert_eq!(
            pass_texture_dimensions(PASS_MEDIAN, source_size, effective_size),
            source_size
        );
        assert_eq!(
            pass_texture_dimensions(PASS_INPUT, source_size, effective_size),
            source_size
        );
    }

    #[test]
    fn other_intermediate_passes_keep_existing_format() {
        // Dead full-resolution RGBA8 slot was removed (`NUM_INTERMEDIATE_PASSES == 6`);
        // verify out-of-range fallback remains `RGBA8`.
        assert_eq!(NUM_INTERMEDIATE_PASSES, 6);
        assert_eq!(
            intermediate_texture_internal_format(NUM_INTERMEDIATE_PASSES),
            glow::RGBA8
        );
    }

    #[test]
    fn deinterlace_shader_contains_three_frame_uniforms() {
        use crate::video::gpu::programs::FS_DEINTERLACE;
        assert!(FS_DEINTERLACE.contains("uniform sampler2D current_frame;"));
        assert!(FS_DEINTERLACE.contains("uniform sampler2D prev_frame;"));
        assert!(FS_DEINTERLACE.contains("uniform sampler2D prev_frame_2;"));
        assert!(FS_DEINTERLACE.contains("uniform int has_prev2;"));
        assert!(FS_DEINTERLACE.contains("uniform int mode;"));
        assert!(FS_DEINTERLACE.contains("uniform float blend_amount;"));
        assert!(FS_DEINTERLACE.contains("uniform float motion_threshold;"));
        assert!(FS_DEINTERLACE.contains("uniform float line_spacing;"));
        assert!(FS_DEINTERLACE.contains("uniform float spatial_mix;"));
    }

    #[test]
    fn deinterlace_bob_dejitter_math() {
        // Simulate a high-contrast horizontal line (e.g. text/HUD edge) bobbing between Field 0 and Field 1:
        // On Frame N (Even field t): scanline y has intensity 1.0
        // On Frame N+1 (Odd field t+1): scanline y has intensity 0.0 (bobbed by 1 field line)
        // On Frame N+2 (Even field t+2): scanline y has intensity 1.0 (same parity as Frame N)
        let frame_t = 1.0f32;
        let frame_t1 = 0.0f32;
        let frame_t2 = 1.0f32;

        // Same-parity difference (t vs t-2):
        let parity_diff = (frame_t - frame_t2).abs();
        assert_eq!(
            parity_diff, 0.0,
            "Same-parity difference must be zero on static bobbing edges"
        );

        // 50% temporal weave on Frame N (curr = t, prev = t-1):
        let weave_n = frame_t * 0.5 + frame_t1 * 0.5;
        // 50% temporal weave on Frame N+1 (curr = t+1, prev = t):
        let weave_n1 = frame_t1 * 0.5 + frame_t * 0.5;

        assert_eq!(weave_n, 0.5);
        assert_eq!(weave_n1, 0.5);
        assert_eq!(
            weave_n, weave_n1,
            "50% weave must produce identical values across consecutive frames, eliminating bob flicker"
        );
    }

    #[test]
    fn history_shift_preserves_distinct_frames_across_repeat_paints() {
        // Exercises the zero-blit 3-slot `DeinterlaceHistoryRing` across new frames,
        // repeat paints (Beam sub-frames / UI repaints), and `!deinterlace_enabled` resets.
        let mut ring = DeinterlaceHistoryRing::new(HISTORY_SLOTS);
        let mut slot_contents = [0u32; NUM_INTERMEDIATE_PASSES];
        let mut last_captured_at = 0u64;

        let arrivals = [
            (100u64, 1u32), // Frame 1 arrival
            (100u64, 1u32), // Frame 1 repeat paint 1
            (100u64, 1u32), // Frame 1 repeat paint 2
            (200u64, 2u32), // Frame 2 arrival
            (200u64, 2u32), // Frame 2 repeat paint 1
            (200u64, 2u32), // Frame 2 repeat paint 2
            (300u64, 3u32), // Frame 3 arrival
            (300u64, 3u32), // Frame 3 repeat paint 1
            (300u64, 3u32), // Frame 3 repeat paint 2
            (400u64, 4u32), // Frame 4 arrival (ring wraps around cleanly)
            (400u64, 4u32), // Frame 4 repeat paint
        ];

        for (step, (pts, frame_id)) in arrivals.iter().enumerate() {
            let is_new_frame = *pts != last_captured_at;
            let write_slot = ring.select_write_slot(HistorySlotRequest {
                deinterlace_enabled: true,
                is_new_frame,
            });
            if is_new_frame {
                slot_contents[write_slot] = *frame_id;
                last_captured_at = *pts;
            }
            let (curr_slot, prev1_slot, prev2_slot, has_prev2) = ring.active_slots();
            assert_eq!(curr_slot, write_slot);

            match step {
                0..=2 => {
                    assert_eq!(slot_contents[curr_slot], 1);
                    assert_eq!(slot_contents[prev1_slot], 1);
                    assert!(!has_prev2);
                    assert_eq!(ring.count, 1);
                }
                3..=5 => {
                    assert_eq!(slot_contents[curr_slot], 2);
                    assert_eq!(slot_contents[prev1_slot], 1);
                    assert!(!has_prev2);
                    assert_eq!(ring.count, 2);
                }
                6..=8 => {
                    assert_eq!(slot_contents[curr_slot], 3, "Current frame must remain 3");
                    assert_eq!(
                        slot_contents[prev1_slot], 2,
                        "prev1 must remain Frame 2 across repeat paints"
                    );
                    assert_eq!(
                        slot_contents[prev2_slot], 1,
                        "prev2 must remain Frame 1 across repeat paints"
                    );
                    assert!(has_prev2);
                    assert_eq!(ring.count, 3);
                }
                9..=10 => {
                    assert_eq!(slot_contents[curr_slot], 4);
                    assert_eq!(slot_contents[prev1_slot], 3);
                    assert_eq!(slot_contents[prev2_slot], 2);
                    assert!(has_prev2);
                    assert_eq!(ring.count, 4);
                }
                _ => unreachable!(),
            }
        }

        // Disabling deinterlace resets the ring and writes straight to `PASS_INPUT` with zero blits.
        let non_deint_slot = ring.select_write_slot(HistorySlotRequest {
            deinterlace_enabled: false,
            is_new_frame: true,
        });
        assert_eq!(non_deint_slot, PASS_INPUT);
        assert_eq!(ring.count, 0);
    }

    #[test]
    fn preprocess_cache_sig_fallback_hits_and_invalidates() {
        let tex1 = glow::NativeTexture(NonZero::new(1).unwrap());
        let tex2 = glow::NativeTexture(NonZero::new(2).unwrap());
        let scan_and_color = [
            0.0f32.to_bits(),
            0.0f32.to_bits(),
            0.0f32.to_bits(),
            0.0f32.to_bits(),
            1.0f32.to_bits(),
            1.0f32.to_bits(),
        ];
        let deint_params = [
            0.5f32.to_bits(),
            0.08f32.to_bits(),
            1.0f32.to_bits(),
            0.5f32.to_bits(),
        ];
        let fft_thresh = [0.0f32.to_bits(), 0.0f32.to_bits()];

        let make_fallback_sig = |tex: Option<glow::Texture>,
                                 ts: Option<i64>,
                                 fastpath: bool|
         -> Option<PreprocessCacheSig> {
            build_preprocess_cache_sig(&PreprocessCacheKeyInput {
                raw_captured_at: None,
                fallback_texture: tex,
                fallback_captured_at: ts,
                resolution: (1280, 800),
                effective_res: (1280, 800),
                scaler_filter: 0,
                fsr1_sharpness_bits: 0,
                allow_srgb_passthrough_fastpath: fastpath,
                scan_and_color,
                deinterlace_enabled: false,
                deinterlace_mode: 0,
                deinterlace_params: deint_params,
                framegen_enabled: false,
                framegen_show_interpolated: false,
                framegen_params: [0; 3],
                median_enabled: false,
                median_mix_bits: 0.0f32.to_bits(),
                fft_enabled: false,
                fft_thresholds: fft_thresh,
                fft_gen: 0,
            })
        };

        // Unversioned fallback (`None` or `<= 0`) must not falsely hit cache
        assert_eq!(make_fallback_sig(Some(tex1), None, false), None);
        assert_eq!(make_fallback_sig(Some(tex1), Some(0), false), None);

        // Repeat paint of identical `(tex1, 100, fastpath=false)` hits cache
        let sig_a1 = make_fallback_sig(Some(tex1), Some(100), false).expect("valid fallback sig");
        let sig_a2 = make_fallback_sig(Some(tex1), Some(100), false).expect("valid fallback sig");
        assert_eq!(sig_a1, sig_a2);

        // Changing `captured_at`, `fallback_texture`, or `allow_srgb_passthrough_fastpath` invalidates
        let sig_new_ts = make_fallback_sig(Some(tex1), Some(101), false).unwrap();
        let sig_new_tex = make_fallback_sig(Some(tex2), Some(100), false).unwrap();
        let sig_fastpath = make_fallback_sig(Some(tex1), Some(100), true).unwrap();
        assert_ne!(sig_a1, sig_new_ts);
        assert_ne!(sig_a1, sig_new_tex);
        assert_ne!(sig_a1, sig_fastpath);

        // Switching from `Fallback` to `Raw` with the same timestamp also invalidates
        let raw_frame = RawFrame {
            captured_at: 100,
            rate: crate::replay::config::Rate { num: 60, den: 1 },
            width: 1280,
            height: 800,
            data: Vec::new(),
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };
        let sig_raw = build_preprocess_cache_sig(&PreprocessCacheKeyInput {
            raw_captured_at: Some(raw_frame.captured_at),
            fallback_texture: Some(tex1),
            fallback_captured_at: Some(100),
            resolution: (1280, 800),
            effective_res: (1280, 800),
            scaler_filter: 0,
            fsr1_sharpness_bits: 0,
            allow_srgb_passthrough_fastpath: false,
            scan_and_color,
            deinterlace_enabled: false,
            deinterlace_mode: 0,
            deinterlace_params: deint_params,
            framegen_enabled: false,
            framegen_show_interpolated: false,
            framegen_params: [0; 3],
            median_enabled: false,
            median_mix_bits: 0.0f32.to_bits(),
            fft_enabled: false,
            fft_thresholds: fft_thresh,
            fft_gen: 0,
        })
        .unwrap();
        assert_ne!(sig_a1, sig_raw);

        // Switching framegen between interpolated (t=0.5) and real (t=1.0) invalidates cache
        let sig_fg_interp = build_preprocess_cache_sig(&PreprocessCacheKeyInput {
            raw_captured_at: Some(raw_frame.captured_at),
            fallback_texture: None,
            fallback_captured_at: None,
            resolution: (1280, 800),
            effective_res: (1280, 800),
            scaler_filter: 0,
            fsr1_sharpness_bits: 0,
            allow_srgb_passthrough_fastpath: false,
            scan_and_color,
            deinterlace_enabled: false,
            deinterlace_mode: 0,
            deinterlace_params: deint_params,
            framegen_enabled: true,
            framegen_show_interpolated: true,
            framegen_params: [0; 3],
            median_enabled: false,
            median_mix_bits: 0.0f32.to_bits(),
            fft_enabled: false,
            fft_thresholds: fft_thresh,
            fft_gen: 0,
        })
        .unwrap();
        let sig_fg_real = build_preprocess_cache_sig(&PreprocessCacheKeyInput {
            raw_captured_at: Some(raw_frame.captured_at),
            fallback_texture: None,
            fallback_captured_at: None,
            resolution: (1280, 800),
            effective_res: (1280, 800),
            scaler_filter: 0,
            fsr1_sharpness_bits: 0,
            allow_srgb_passthrough_fastpath: false,
            scan_and_color,
            deinterlace_enabled: false,
            deinterlace_mode: 0,
            deinterlace_params: deint_params,
            framegen_enabled: true,
            framegen_show_interpolated: false,
            framegen_params: [0; 3],
            median_enabled: false,
            median_mix_bits: 0.0f32.to_bits(),
            fft_enabled: false,
            fft_thresholds: fft_thresh,
            fft_gen: 0,
        })
        .unwrap();
        assert_ne!(sig_fg_interp, sig_fg_real);

        // Changing FSR 1.0 sharpness invalidates the preprocess cache signature
        let sig_fsr_lo = build_preprocess_cache_sig(&PreprocessCacheKeyInput {
            raw_captured_at: Some(raw_frame.captured_at),
            fallback_texture: None,
            fallback_captured_at: None,
            resolution: (1280, 800),
            effective_res: (2560, 1600),
            scaler_filter: ScalerFilter::Fsr1 as u8,
            fsr1_sharpness_bits: 0.25f32.to_bits(),
            allow_srgb_passthrough_fastpath: false,
            scan_and_color,
            deinterlace_enabled: false,
            deinterlace_mode: 0,
            deinterlace_params: deint_params,
            framegen_enabled: false,
            framegen_show_interpolated: false,
            framegen_params: [0; 3],
            median_enabled: false,
            median_mix_bits: 0.0f32.to_bits(),
            fft_enabled: false,
            fft_thresholds: fft_thresh,
            fft_gen: 0,
        })
        .unwrap();
        let sig_fsr_hi = build_preprocess_cache_sig(&PreprocessCacheKeyInput {
            raw_captured_at: Some(raw_frame.captured_at),
            fallback_texture: None,
            fallback_captured_at: None,
            resolution: (1280, 800),
            effective_res: (2560, 1600),
            scaler_filter: ScalerFilter::Fsr1 as u8,
            fsr1_sharpness_bits: 0.85f32.to_bits(),
            allow_srgb_passthrough_fastpath: false,
            scan_and_color,
            deinterlace_enabled: false,
            deinterlace_mode: 0,
            deinterlace_params: deint_params,
            framegen_enabled: false,
            framegen_show_interpolated: false,
            framegen_params: [0; 3],
            median_enabled: false,
            median_mix_bits: 0.0f32.to_bits(),
            fft_enabled: false,
            fft_thresholds: fft_thresh,
            fft_gen: 0,
        })
        .unwrap();
        assert_ne!(sig_fsr_lo, sig_fsr_hi);
    }

    #[test]
    fn mipmap_generation_tracks_source_frame_and_invalidates() {
        let tex1 = glow::NativeTexture(NonZero::new(10).unwrap());
        let tex2 = glow::NativeTexture(NonZero::new(11).unwrap());
        let mut state = MipmapTrackingState::default();

        // First consumer (`draw_retro_frame`) on frame 50 generates mipmaps
        assert!(check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex1,
                source_frame_id: 50,
                res: (640, 480),
            },
        ));
        // Second consumer (`draw_night_mode_glow`) in the same paint skips regeneration
        assert!(!check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex1,
                source_frame_id: 50,
                res: (640, 480),
            },
        ));

        // Next Beam sub-frame / idle UI repaint (`generated_this_paint` reset to `false`, same frame 50)
        state.generated_this_paint = false;
        assert!(!check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex1,
                source_frame_id: 50,
                res: (640, 480),
            },
        ));

        // New video frame 51 regenerates mipmaps
        state.generated_this_paint = false;
        assert!(check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex1,
                source_frame_id: 51,
                res: (640, 480),
            },
        ));

        // Changing texture (`run_pixelate` toggled) or resolution on frame 51 regenerates
        state.generated_this_paint = false;
        assert!(check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex2,
                source_frame_id: 51,
                res: (640, 480),
            },
        ));
        assert!(check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex2,
                source_frame_id: 51,
                res: (320, 240),
            },
        ));

        // Explicit invalidation (`preprocess_video_chain` re-rendered `video_tex` on slider change)
        state.last_mipmapped = None;
        state.generated_this_paint = false;
        assert!(check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex2,
                source_frame_id: 51,
                res: (320, 240),
            },
        ));

        // Unversioned source (`frame_id <= 0`) falls back to once-per-paint
        state.generated_this_paint = false;
        assert!(check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex1,
                source_frame_id: 0,
                res: (640, 480),
            },
        ));
        assert!(!check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex1,
                source_frame_id: 0,
                res: (640, 480),
            },
        ));
        state.generated_this_paint = false;
        assert!(check_and_record_mipmap(
            &mut state,
            MipmapCheckInput {
                texture: tex1,
                source_frame_id: 0,
                res: (640, 480),
            },
        ));
    }

    #[test]
    fn overlay_batch_concatenates_meshes_and_offsets_indices() {
        let mk_mesh =
            |tex_id: egui::TextureId, clip: egui::Rect, v_count: usize, tri_indices: &[u32]| {
                let mut mesh = egui::Mesh::with_texture(tex_id);
                for i in 0..v_count {
                    mesh.vertices.push(egui::epaint::Vertex {
                        pos: egui::pos2(i as f32 * 10.0, 10.0),
                        uv: egui::pos2(0.0, 0.0),
                        color: egui::Color32::WHITE,
                    });
                }
                mesh.indices.extend_from_slice(tri_indices);
                egui::ClippedPrimitive {
                    clip_rect: clip,
                    primitive: egui::epaint::Primitive::Mesh(mesh),
                }
            };

        let widget_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let full_clip = widget_rect;
        let popup_clip =
            egui::Rect::from_min_max(egui::pos2(100.0, 80.0), egui::pos2(300.0, 280.0));

        let comments = vec![
            mk_mesh(
                egui::TextureId::Managed(0),
                full_clip,
                4,
                &[0, 1, 2, 0, 2, 3],
            ),
            mk_mesh(egui::TextureId::Managed(0), full_clip, 3, &[0, 1, 2]),
        ];
        let popup = vec![mk_mesh(
            egui::TextureId::User(7),
            popup_clip,
            4,
            &[0, 1, 2, 2, 3, 0],
        )];

        let mut batch = OverlayBatchBuffers::default();
        assemble_overlay_batch(
            &[&comments, &popup],
            OverlayBatchGeometry {
                widget_rect,
                output_size: (1280.0, 960.0),
                clip_limit: Some([0, 0, 1000, 960]),
            },
            &mut batch,
        );

        assert_eq!(batch.vertices.len(), 11);
        assert_eq!(
            batch.indices,
            vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 7, 8, 9, 9, 10, 7]
        );
        // First two meshes share `(Managed(0), scissor)` and coalesce into a single draw command!
        assert_eq!(batch.draws.len(), 2);
        assert_eq!(
            batch.draws[0],
            OverlayDrawCmd {
                texture_id: egui::TextureId::Managed(0),
                scissor: [0, 0, 1000, 960],
                first_index: 0,
                index_count: 9,
            }
        );
        assert_eq!(
            batch.draws[1],
            OverlayDrawCmd {
                texture_id: egui::TextureId::User(7),
                scissor: [200, 400, 400, 400],
                first_index: 9,
                index_count: 6,
            }
        );
    }

    #[test]
    fn test_srgb_linearization_roundtrip() {
        fn to_linear(c: f32) -> f32 {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }

        fn to_srgb(c: f32) -> f32 {
            if c < 0.0031308 {
                c * 12.92
            } else {
                1.055 * c.powf(0.41666) - 0.055
            }
        }

        // Test near-black values (e.g. 0.05, which was washed out to ~0.24 without linearization)
        for i in 0..=255 {
            let srgb = i as f32 / 255.0;
            let linear = to_linear(srgb);
            let roundtrip = to_srgb(linear);
            assert!(
                (srgb - roundtrip).abs() < 0.005,
                "Linearization roundtrip failed for {srgb}: got {roundtrip}"
            );
        }

        // Verify that without linearization (double gamma), near-black is severely elevated
        let near_black = 0.05;
        let double_gamma = to_srgb(near_black);
        assert!(
            double_gamma > 0.20,
            "Double gamma must elevate near-black: got {double_gamma}"
        );
    }

    #[test]
    fn audio_reactive_shader_contains_all_renderer_uniforms() {
        let required_uniforms = [
            "input_texture",
            "outputResolution",
            "source_size",
            "horizontal_stretch",
            "border_crop",
            "warp",
            "corner_size",
            "filter_type",
            "time",
            "master_intensity",
            "low_env",
            "mid_env",
            "high_env",
            "transient_env",
            "stereo_balance",
            "spring_pos",
            "phase_accum",
            "deflection_shake",
            "stereo_tug",
            "flyback_pump",
            "rgb_deconvergence",
            "scanline_wave",
            "phosphor_surge",
            "sync_tear",
        ];
        for name in required_uniforms {
            assert!(
                FS_AUDIO_REACTIVE.contains(name),
                "FS_AUDIO_REACTIVE is missing uniform declaration or usage for `{name}`"
            );
        }
    }

    #[test]
    fn input_shaders_contain_brightness_and_gamma_uniforms() {
        for (shader_name, src) in [
            ("FS_YUV_PLANAR", FS_YUV_PLANAR),
            ("FS_YUYV_PACKED", FS_YUYV_PACKED),
            ("FS_LINEARIZE", FS_LINEARIZE),
        ] {
            assert!(
                src.contains("uniform float brightness;"),
                "{shader_name} is missing `uniform float brightness;`"
            );
            assert!(
                src.contains("uniform float gamma;"),
                "{shader_name} is missing `uniform float gamma;`"
            );
            assert!(
                src.contains("ApplyBrightnessGamma"),
                "{shader_name} is missing `ApplyBrightnessGamma`"
            );
        }
    }

    #[test]
    fn test_brightness_and_gamma_adjustment_math() {
        fn apply_brightness_gamma(mut c: f32, brightness: f32, gamma: f32) -> f32 {
            if (gamma - 1.0).abs() > 0.0001 {
                c = c.max(0.0).powf(1.0 / gamma.max(0.01));
            }
            c *= brightness.max(0.0);
            c.clamp(0.0, 1.0)
        }

        // Neutral settings preserve signal identically
        assert_eq!(apply_brightness_gamma(0.5, 1.0, 1.0), 0.5);

        // Higher gamma (> 1.0) lifts midtones while keeping 0 and 1 anchored
        let lifted = apply_brightness_gamma(0.5, 1.0, 2.0);
        assert!(lifted > 0.70 && lifted < 0.71, "got {lifted}");
        assert_eq!(apply_brightness_gamma(0.0, 1.0, 2.0), 0.0);
        assert_eq!(apply_brightness_gamma(1.0, 1.0, 2.0), 1.0);

        // Lower gamma (< 1.0) darkens midtones
        let darkened = apply_brightness_gamma(0.5, 1.0, 0.5);
        assert!((darkened - 0.25).abs() < 1e-5, "got {darkened}");

        // Brightness scales signal and clamps to [0, 1]
        assert!((apply_brightness_gamma(0.4, 1.5, 1.0) - 0.6).abs() < 1e-5);
        assert_eq!(apply_brightness_gamma(0.8, 2.0, 1.0), 1.0);
    }

    #[test]
    #[ignore = "opt-in Mesa software EGL readback; set LIBGL_ALWAYS_SOFTWARE=1 EGL_PLATFORM=surfaceless"]
    fn fsr1_upscales_and_records_telemetry_and_sharpness() {
        let egl = software_gl::SoftwareGl::new(320, 240);
        let gl = make_test_gl_arc(&egl);
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);

        // 160x120 source with a blurred S-curve vertical step edge at x=79..80 (40 -> 65 -> 175 -> 200)
        let mut small_pixels = vec![0u8; 160 * 120 * 4];
        for y in 0..120 {
            for x in 0..160 {
                let v = if x < 79 {
                    40u8
                } else if x == 79 {
                    65u8
                } else if x == 80 {
                    175u8
                } else {
                    200u8
                };
                let idx = (y * 160 + x) * 4;
                small_pixels[idx] = v;
                small_pixels[idx + 1] = v;
                small_pixels[idx + 2] = v;
                small_pixels[idx + 3] = 255;
            }
        }
        let small_frame = RawFrame {
            captured_at: 1,
            rate: crate::replay::config::Rate { num: 60, den: 1 },
            width: 160,
            height: 120,
            data: small_pixels,
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };

        let output = (320.0, 240.0);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(output.0, output.1));

        let render = |renderer: &mut CrtFilterRenderer,
                      frame: &RawFrame,
                      scaler: ScalerFilter,
                      sharpness: f32| {
            let area = renderer.draw_passthrough(
                &gl,
                &painter,
                Some(frame),
                &PassthroughDrawRequest {
                    widget_rect: rect,
                    fallback_texture: None,
                    resolution: (frame.width, frame.height),
                    output_size: output,
                    background_color: [0.0, 0.0, 0.0],
                    horizontal_stretch: 1.0,
                    vibrance: 1.0,
                    scaler_filter: scaler as u8,
                    fsr1_sharpness: sharpness,
                    border_crop: [0.0, 0.0, 0.0, 0.0],
                    scan_color: ScanColorAdjustments::default(),
                    deinterlace: DeinterlaceSettings::default(),
                    median: MedianSettings::default(),
                    fft: FftFilterRequest::default(),
                    post_effects: PostEffectsInput::default(),
                    time: 0.0,
                    mouse: SoftwareMouseOverlay::default(),
                    skip_popup: false,
                },
            );
            read_framebuffer_pixels_raw(&gl, area).unwrap().0
        };

        // 1. 2x upscale with sharpness = 0.0 (EASU active, RCAS neutral)
        let px_soft = render(&mut renderer, &small_frame, ScalerFilter::Fsr1, 0.0);
        assert_eq!(
            renderer.last_fsr1_run(),
            Some(Fsr1RunInfo {
                input_size: (160, 120),
                output_size: (320, 240),
                easu_ran: true,
                rcas_sharpness: 0.0,
                run_count: 1,
            })
        );
        let mid_y = 120usize;
        let sample_r = |buf: &[u8], x: usize| buf[(mid_y * 320 + x) * 4] as i32;
        assert!(
            (sample_r(&px_soft, 40) - 40).abs() <= 2,
            "Left interior should preserve dark gray (~40), got {}",
            sample_r(&px_soft, 40)
        );
        assert!(
            (sample_r(&px_soft, 280) - 200).abs() <= 2,
            "Right interior should preserve bright gray (~200), got {}",
            sample_r(&px_soft, 280)
        );

        // 2. Same frame with sharpness = 1.0 invalidates cache and steepens edge contrast
        let px_sharp = render(&mut renderer, &small_frame, ScalerFilter::Fsr1, 1.0);
        assert_eq!(
            renderer.last_fsr1_run(),
            Some(Fsr1RunInfo {
                input_size: (160, 120),
                output_size: (320, 240),
                easu_ran: true,
                rcas_sharpness: 1.0,
                run_count: 2,
            })
        );
        let soft_edge_step = sample_r(&px_soft, 161) - sample_r(&px_soft, 158);
        let sharp_edge_step = sample_r(&px_sharp, 161) - sample_r(&px_sharp, 158);
        assert!(
            sharp_edge_step > soft_edge_step,
            "RCAS sharpness=1.0 must steepen edge contrast over sharpness=0.0 (sharp={sharp_edge_step}, soft={soft_edge_step})"
        );

        // 3. 1x native frame skips EASU and runs RCAS only
        let native_frame = RawFrame {
            captured_at: 2,
            rate: crate::replay::config::Rate { num: 60, den: 1 },
            width: 320,
            height: 240,
            data: vec![128u8; 320 * 240 * 4],
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };
        let _ = render(&mut renderer, &native_frame, ScalerFilter::Fsr1, 0.85);
        assert_eq!(
            renderer.last_fsr1_run(),
            Some(Fsr1RunInfo {
                input_size: (320, 240),
                output_size: (320, 240),
                easu_ran: false,
                rcas_sharpness: 0.85,
                run_count: 3,
            })
        );

        // 4. Switching away from FSR 1.0 clears active telemetry
        let _ = render(&mut renderer, &native_frame, ScalerFilter::Bilinear, 0.85);
        assert_eq!(renderer.last_fsr1_run(), None);

        renderer.destroy(&gl);
        painter.destroy();
    }

    #[test]
    #[ignore = "opt-in Mesa software EGL readback; set LIBGL_ALWAYS_SOFTWARE=1 EGL_PLATFORM=surfaceless"]
    fn ffx_framegen_interpolates_motion_and_handles_scene_cuts() {
        let width = 160u32;
        let height = 128u32;
        let egl = software_gl::SoftwareGl::new(width as i32, height as i32);
        let gl = make_test_gl_arc(&egl);
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);

        let make_box_frame =
            |captured_at: i64, box_x: u32, box_y: u32, box_size: u32| -> RawFrame {
                let mut data = vec![0u8; (width * height * 4) as usize];
                for y in 0..height {
                    for x in 0..width {
                        let in_box = x >= box_x
                            && x < box_x + box_size
                            && y >= box_y
                            && y < box_y + box_size;
                        let v = if in_box { 235u8 } else { 20u8 };
                        let idx = ((y * width + x) * 4) as usize;
                        data[idx] = v;
                        data[idx + 1] = v;
                        data[idx + 2] = v;
                        data[idx + 3] = 255;
                    }
                }
                RawFrame {
                    captured_at,
                    rate: crate::replay::config::Rate { num: 30, den: 1 },
                    width,
                    height,
                    data,
                    format: Pixel::RGBA,
                    color_range: crate::video::types::ColorRange::Full,
                }
            };

        let output = (width as f32, height as f32);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(output.0, output.1));

        let render_passthrough = |renderer: &mut CrtFilterRenderer,
                                  frame: &RawFrame,
                                  req: FrameGenPaintRequest|
         -> Vec<u8> {
            renderer.framegen_next_paint = Some(req);
            let area = renderer.draw_passthrough(
                &gl,
                &painter,
                Some(frame),
                &PassthroughDrawRequest {
                    widget_rect: rect,
                    fallback_texture: None,
                    resolution: (frame.width, frame.height),
                    output_size: output,
                    background_color: [0.0, 0.0, 0.0],
                    horizontal_stretch: 1.0,
                    vibrance: 1.0,
                    scaler_filter: ScalerFilter::Bilinear as u8,
                    fsr1_sharpness: super::super::DEFAULT_FSR1_SHARPNESS,
                    border_crop: [0.0, 0.0, 0.0, 0.0],
                    scan_color: ScanColorAdjustments::default(),
                    deinterlace: DeinterlaceSettings::default(),
                    median: MedianSettings::default(),
                    fft: FftFilterRequest::default(),
                    post_effects: PostEffectsInput::default(),
                    time: 0.0,
                    mouse: SoftwareMouseOverlay::default(),
                    skip_popup: false,
                },
            );
            read_framebuffer_pixels_raw(&gl, area).unwrap().0
        };

        // Frame 1: 24x24 bright box at x = 32..56, y = 48..72 (CRT filters OFF / passthrough).
        let f1 = make_box_frame(100_000, 32, 48, 24);
        let _ = render_passthrough(
            &mut renderer,
            &f1,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                ..Default::default()
            },
        );

        // Frame 2: Box shifted right by +16 px to x = 48..72.
        // Midpoint interpolated frame MUST reconstruct the box at x = 40..64 (center x = 52)
        // EVEN WHEN async/Constant OCR captures on the exact same Interpolated beat, AND the
        // async OCR readback MUST simultaneously receive the crisp un-interpolated Real F2
        // (box at x = 48..72) without interrupting display or Replay interpolation!
        let f2 = make_box_frame(133_333, 48, 48, 24);
        renderer.capture_ocr_async_next_paint = true;
        let px_interp = render_passthrough(
            &mut renderer,
            &f2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
            gl.finish();
        }
        let info = renderer
            .last_framegen_run()
            .expect("framegen telemetry should be populated");
        assert!(
            info.supported,
            "Mesa OpenGL 4.5 should support GL 4.3 compute; init_error={:?}",
            renderer.framegen.init_error()
        );
        assert_eq!(info.input_size, (width, height));
        assert_eq!(info.generated_count, 1);
        assert!(info.showing_interpolated);
        assert!(
            !info.last_scene_cut,
            "Smooth +16px motion must not trip SCD"
        );

        let sample_luma = |buf: &[u8], x: u32, y: u32| -> i32 {
            // Note: GL readback is bottom-to-top; box is vertically centered at y=48..72 (symmetric around 60).
            buf[((y * width + x) * 4) as usize] as i32
        };
        let row = 60u32;
        // Center of interpolated box at x=52 must be bright (~235).
        let center_mid = sample_luma(&px_interp, 52, row);
        // Leading midpoint region x=44..47 (only bright in F1, dark in F2) & x=57..62 (only bright in F2, dark in F1)
        // must BOTH be bright in the motion-compensated midpoint frame!
        let mid_left = sample_luma(&px_interp, 44, row);
        let mid_right = sample_luma(&px_interp, 60, row);
        // Old box trail at x=34 (vacated by F2) and arriving front at x=69 (not reached yet at t=0.5) must stay dark!
        let trail_vacated = sample_luma(&px_interp, 34, row);
        let front_unreached = sample_luma(&px_interp, 69, row);
        assert!(
            center_mid > 200 && mid_left > 180 && mid_right > 180,
            "Interpolated box should be reconstructed at x=40..64 even with async OCR active (mid_left={mid_left}, center={center_mid}, mid_right={mid_right})"
        );
        assert!(
            trail_vacated < 70 && front_unreached < 70,
            "Vacated trail (x=34: {trail_vacated}) and unreached front (x=69: {front_unreached}) must not ghost"
        );

        // Presenting real F2 afterwards must show box at x=48..72 (x=69 bright, x=44 dark) without re-running OF,
        // and poll/complete the async OCR readback that was launched on the Interpolated beat above.
        let px_real = render_passthrough(
            &mut renderer,
            &f2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                ..Default::default()
            },
        );
        let (ocr_px, ocr_w, ocr_h) = renderer
            .last_ocr_capture
            .take()
            .expect("Async OCR capture launched on Interpolated beat should complete cleanly");
        assert_eq!((ocr_w, ocr_h), (width, height));
        assert!(
            sample_luma(&ocr_px, 69, row) > 200 && sample_luma(&ocr_px, 44, row) < 50,
            "Async OCR launched during Interpolated beat must read crisp Real F2 (x=69: {}, x=44: {})",
            sample_luma(&ocr_px, 69, row),
            sample_luma(&ocr_px, 44, row)
        );
        assert!(sample_luma(&px_real, 69, row) > 200);
        assert!(sample_luma(&px_real, 44, row) < 50);
        assert_eq!(renderer.last_framegen_run().unwrap().generated_count, 1);

        // Frame 3: Hard scene cut (entirely bright frame v=220) -> SCD must trigger and output real F3 cleanly!
        let f3 = RawFrame {
            captured_at: 166_666,
            rate: crate::replay::config::Rate { num: 30, den: 1 },
            width,
            height,
            data: vec![220u8; (width * height * 4) as usize],
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };
        let px_cut = render_passthrough(
            &mut renderer,
            &f3,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let cut_info = renderer.last_framegen_run().unwrap();
        assert!(
            cut_info.last_scene_cut,
            "Hard dark->bright cut must trigger SCD"
        );
        assert!(cut_info.scd_fallback_count >= 1);
        // SCD fallback must present clean F3 (~220), NOT a 50/50 dark-gray ghost (~120)!
        assert!(
            sample_luma(&px_cut, 10, 10) > 205,
            "SCD fallback should output real frame (~220), got {}",
            sample_luma(&px_cut, 10, 10)
        );

        // Textured smooth camera pan (+10 px) with a static HUD bar: verify coherent low-error
        // interpolation across the textured surface (no shattered-glass mosaic artifacts) AND
        // stationary HUD preservation.
        let make_textured_pan = |captured_at: i64, pan_x: f32| -> RawFrame {
            let mut data = vec![0u8; (width * height * 4) as usize];
            for y in 0..height {
                for x in 0..width {
                    let in_hud = (20..70).contains(&x) && (12..22).contains(&y);
                    let v = if in_hud {
                        240u8
                    } else {
                        let wx = x as f32 - pan_x;
                        let wy = y as f32;
                        let wave = 0.5
                            + 0.25 * (wx * 0.18).sin() * (wy * 0.14).cos()
                            + 0.20 * ((wx + wy) * 0.09).sin();
                        (wave.clamp(0.0, 1.0) * 190.0 + 25.0).round() as u8
                    };
                    let idx = ((y * width + x) * 4) as usize;
                    data[idx] = v;
                    data[idx + 1] = v;
                    data[idx + 2] = v;
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                captured_at,
                rate: crate::replay::config::Rate { num: 30, den: 1 },
                width,
                height,
                data,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            }
        };
        let p1 = make_textured_pan(200_000, 0.0);
        let p2 = make_textured_pan(233_333, 10.0);
        let p_gt = make_textured_pan(216_666, 5.0);
        let _ = render_passthrough(
            &mut renderer,
            &p1,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                ..Default::default()
            },
        );
        let px_pan_mid = render_passthrough(
            &mut renderer,
            &p2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let pan_info = renderer.last_framegen_run().unwrap();
        let mut abs_err_sum = 0u64;
        let mut err_vs_p1 = 0u64;
        let mut err_vs_p2 = 0u64;
        let mut count = 0u64;
        for y in 40..(height - 24) {
            for x in 24..(width - 24) {
                let got = sample_luma(&px_pan_mid, x, y);
                let gt_y = height - 1 - y; // GL framebuffer readback is bottom-up vs top-down RawFrame
                let gt = p_gt.data[((gt_y * width + x) * 4) as usize] as i32;
                let v1 = p1.data[((gt_y * width + x) * 4) as usize] as i32;
                let v2 = p2.data[((gt_y * width + x) * 4) as usize] as i32;
                abs_err_sum += (got - gt).unsigned_abs() as u64;
                err_vs_p1 += (got - v1).unsigned_abs() as u64;
                err_vs_p2 += (got - v2).unsigned_abs() as u64;
                count += 1;
            }
        }
        let mae = abs_err_sum as f64 / count.max(1) as f64;
        let mae1 = err_vs_p1 as f64 / count.max(1) as f64;
        let mae2 = err_vs_p2 as f64 / count.max(1) as f64;
        assert!(
            mae < 8.0,
            "Coherent textured pan interpolation should closely match t=0.5 ground truth (MAE={mae:.2}, vs_p1={mae1:.2}, vs_p2={mae2:.2}, pan_info={pan_info:?})"
        );

        let hud_gl_y = height - 1 - 17;
        assert!(
            sample_luma(&px_pan_mid, 45, hud_gl_y) > 215,
            "Static HUD bar must stay crisp during background pan, got {}",
            sample_luma(&px_pan_mid, 45, hud_gl_y)
        );

        renderer.destroy(&gl);
        painter.destroy();
    }

    #[test]
    #[ignore = "opt-in Mesa software EGL readback; set LIBGL_ALWAYS_SOFTWARE=1 EGL_PLATFORM=surfaceless"]
    fn ffx_framegen_handles_fast_camera_rotation_and_whip_fallback() {
        // 640x360 stream exercising all 6 search pyramid levels (level 5 = 20x12, +/-8px = +/-256px range).
        let width = 640u32;
        let height = 360u32;
        let egl = software_gl::SoftwareGl::new(width as i32, height as i32);
        let gl = make_test_gl_arc(&egl);
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);

        // Simulate a 3D camera rotating horizontally by ~96 px/frame (far above the old 64px limit!)
        // with perspective velocity variation across X and a stationary 3rd-person character in center.
        let make_rot_frame = |captured_at: i64, rot_angle: f32| -> RawFrame {
            let mut data = vec![0u8; (width * height * 4) as usize];
            let focal = 520.0f32;
            let cx = width as f32 * 0.5;
            let cy = height as f32 * 0.5;
            for y in 0..height {
                for x in 0..width {
                    // Stationary player character silhouette near center-bottom
                    let dx_c = x as f32 - cx;
                    let dy_c = y as f32 - (cy + 40.0);
                    let in_char = dx_c.abs() < 28.0 && dy_c > -70.0 && dy_c < 90.0;
                    let v = if in_char {
                        // Textured armor pattern so character isn't flat
                        let checker = (((x / 4) + (y / 4)) % 2) as f32;
                        (85.0 + checker * 35.0) as u8
                    } else {
                        // Perspective cylindrical world rotated by `rot_angle`
                        let yaw = ((x as f32 - cx) / focal).atan() + rot_angle;
                        let pitch = ((y as f32 - cy) / focal).atan();
                        let u = yaw * 14.0;
                        let v_coord = pitch * 14.0;
                        let world = 0.5
                            + 0.24 * (u * 1.1).sin() * (v_coord * 1.3).cos()
                            + 0.16 * (u * 2.7 + v_coord * 0.8).sin()
                            + 0.08 * (u * 5.3).cos();
                        (world.clamp(0.0, 1.0) * 185.0 + 30.0).round() as u8
                    };
                    let idx = ((y * width + x) * 4) as usize;
                    data[idx] = v;
                    data[idx + 1] = v;
                    data[idx + 2] = v;
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                captured_at,
                rate: crate::replay::config::Rate { num: 30, den: 1 },
                width,
                height,
                data,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            }
        };

        let output = (width as f32, height as f32);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(output.0, output.1));
        let render = |renderer: &mut CrtFilterRenderer,
                      frame: &RawFrame,
                      req: FrameGenPaintRequest|
         -> Vec<u8> {
            renderer.framegen_next_paint = Some(req);
            let area = renderer.draw_passthrough(
                &gl,
                &painter,
                Some(frame),
                &PassthroughDrawRequest {
                    widget_rect: rect,
                    fallback_texture: None,
                    resolution: (frame.width, frame.height),
                    output_size: output,
                    background_color: [0.0, 0.0, 0.0],
                    horizontal_stretch: 1.0,
                    vibrance: 1.0,
                    scaler_filter: ScalerFilter::Bilinear as u8,
                    fsr1_sharpness: super::super::DEFAULT_FSR1_SHARPNESS,
                    border_crop: [0.0, 0.0, 0.0, 0.0],
                    scan_color: ScanColorAdjustments::default(),
                    deinterlace: DeinterlaceSettings::default(),
                    median: MedianSettings::default(),
                    fft: FftFilterRequest::default(),
                    post_effects: PostEffectsInput::default(),
                    time: 0.0,
                    mouse: SoftwareMouseOverlay::default(),
                    skip_popup: false,
                },
            );
            read_framebuffer_pixels_raw(&gl, area).unwrap().0
        };

        // 0.185 rad * 520 focal ~= 96 px/frame rotation (~106 deg/sec at 30 FPS)!
        let r1 = make_rot_frame(100_000, 0.0);
        let r2 = make_rot_frame(133_333, 0.185);
        let r_gt = make_rot_frame(116_666, 0.0925);

        let _ = render(
            &mut renderer,
            &r1,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                ..Default::default()
            },
        );
        let px_mid = render(
            &mut renderer,
            &r2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let rot_info = renderer.last_framegen_run().unwrap();
        assert!(
            !rot_info.last_scene_cut,
            "Smooth ~96px camera rotation should interpolate cleanly without tripping fallback ({rot_info:?})"
        );

        // Measure MAE across the rotating background (excluding character center & newly revealed edge).
        let mut err_interp = 0u64;
        let mut err_uninterp = 0u64;
        let mut count = 0u64;
        for y in 24..(height - 24) {
            for x in 120..(width - 120) {
                if (x as i32 - 320).abs() < 64 {
                    continue;
                }
                let gt_y = height - 1 - y;
                let got = px_mid[((y * width + x) * 4) as usize] as i32;
                let gt = r_gt.data[((gt_y * width + x) * 4) as usize] as i32;
                let raw = r2.data[((gt_y * width + x) * 4) as usize] as i32;
                err_interp += (got - gt).unsigned_abs() as u64;
                err_uninterp += (raw - gt).unsigned_abs() as u64;
                count += 1;
            }
        }
        let mae_interp = err_interp as f64 / count.max(1) as f64;
        let mae_raw = err_uninterp as f64 / count.max(1) as f64;
        assert!(
            mae_interp < 10.0 && mae_interp < mae_raw * 0.35,
            "96px/frame perspective rotation must reconstruct t=0.5 cleanly (mae_interp={mae_interp:.2}, mae_raw={mae_raw:.2})"
        );

        // CRITICAL 3rd-person character head check: the stationary 56px-wide character head sits
        // in the middle of a 96px/frame camera spin (background jumps completely across the head!).
        // Verify BOTH (1) the character head itself is NOT eaten/torn by the background motion,
        // AND (2) the 48px disocclusion/occlusion halo immediately left & right of the head stays clean!
        let mut head_err = 0u64;
        let mut head_count = 0u64;
        let mut halo_err = 0u64;
        let mut halo_raw_err = 0u64;
        let mut halo_count = 0u64;
        // Top-down character Y is (180+40-70)..(180+40+90) = 150..310; head region = top-down y=158..220.
        for gt_y in 158..220u32 {
            let gl_y = height - 1 - gt_y;
            // Inside character head (top-down x=296..344, 4px inset from silhouette)
            for x in 296..344u32 {
                let got = px_mid[((gl_y * width + x) * 4) as usize] as i32;
                let gt = r_gt.data[((gt_y * width + x) * 4) as usize] as i32;
                head_err += (got - gt).unsigned_abs() as u64;
                head_count += 1;
            }
            // Disocclusion & occlusion halo immediately left (240..288) and right (352..400) of the head!
            for x in (240..288u32).chain(352..400u32) {
                let got = px_mid[((gl_y * width + x) * 4) as usize] as i32;
                let gt = r_gt.data[((gt_y * width + x) * 4) as usize] as i32;
                let raw = r2.data[((gt_y * width + x) * 4) as usize] as i32;
                halo_err += (got - gt).unsigned_abs() as u64;
                halo_raw_err += (raw - gt).unsigned_abs() as u64;
                halo_count += 1;
            }
        }
        let head_mae = head_err as f64 / head_count.max(1) as f64;
        let halo_mae = halo_err as f64 / halo_count.max(1) as f64;
        let halo_raw_mae = halo_raw_err as f64 / halo_count.max(1) as f64;
        assert!(
            head_mae < 6.0,
            "Stationary character head must NOT be eaten/torn by spinning background (head_mae={head_mae:.2})"
        );
        assert!(
            halo_mae < 14.0 && halo_mae < halo_raw_mae * 0.55,
            "Disocclusion/occlusion halo around character head must stay clean (halo_mae={halo_mae:.2}, halo_raw_mae={halo_raw_mae:.2})"
        );

        // Chaotic unmatchable frame with identical global histogram (high-frequency scrambled noise):
        // global consistency quality gate MUST trigger clean real-frame fallback!
        let mut chaotic_data = vec![0u8; (width * height * 4) as usize];
        let mut seed = 0x1234_5678u32;
        for i in 0..(width * height) as usize {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (((seed >> 24) as f32 / 255.0) * 185.0 + 30.0) as u8;
            chaotic_data[i * 4] = v;
            chaotic_data[i * 4 + 1] = v;
            chaotic_data[i * 4 + 2] = v;
            chaotic_data[i * 4 + 3] = 255;
        }
        let r_whip = RawFrame {
            captured_at: 166_666,
            rate: crate::replay::config::Rate { num: 30, den: 1 },
            width,
            height,
            data: chaotic_data,
            format: Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
        };
        let px_whip = render(
            &mut renderer,
            &r_whip,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let whip_info = renderer.last_framegen_run().unwrap();
        assert!(
            whip_info.last_scene_cut,
            "Unmatchable chaotic whip frame must trip AFMF-style global quality gate ({whip_info:?})"
        );
        // Verify fallback returned clean un-warped `r_whip` pixel-for-pixel.
        let mut fallback_err = 0u64;
        for y in 40..80 {
            for x in 40..80 {
                let gt_y = height - 1 - y;
                let got = px_whip[((y * width + x) * 4) as usize] as i32;
                let expected = r_whip.data[((gt_y * width + x) * 4) as usize] as i32;
                fallback_err += (got - expected).unsigned_abs() as u64;
            }
        }
        assert!(
            (fallback_err as f64 / 1600.0) < 2.0,
            "Global quality gate fallback must output clean un-warped curr frame"
        );

        // Stress test 2: Realistic round smooth-shaded 3rd-person head (dark hair + smooth skin,
        // curved silhouette cutting diagonally across 8x8 blocks, +2px/+1px subtle head sway,
        // +/-2/255 HEVC-like luma noise) during a 96px/frame spin with Artifact Guard = 85%!
        let make_smooth_head_rot =
            |captured_at: i64, rot_angle: f32, head_off: (f32, f32), noise_seed: u32| -> RawFrame {
                let mut data = vec![0u8; (width * height * 4) as usize];
                let focal = 520.0f32;
                let cx = width as f32 * 0.5;
                let cy = height as f32 * 0.5;
                let head_cx = cx + head_off.0;
                let head_cy = 175.0 + head_off.1;
                let head_r = 22.0f32;
                for y in 0..height {
                    for x in 0..width {
                        let fx = x as f32;
                        let fy = y as f32;
                        let hdx = fx - head_cx;
                        let hdy = fy - head_cy;
                        let in_head = (hdx * hdx + hdy * hdy) <= head_r * head_r;
                        let in_torso = (fx - head_cx).abs() < 34.0
                            && fy > head_cy + head_r - 2.0
                            && fy < head_cy + 125.0;
                        let mut v = if in_head {
                            // Smooth dark hair on upper hemisphere, smooth lit skin on lower hemisphere.
                            let nx = hdx / head_r;
                            let ny = hdy / head_r;
                            let nz = (1.0 - nx * nx - ny * ny).max(0.0).sqrt();
                            if ny < -0.15 {
                                (36.0 + 18.0 * nz + 4.0 * (nx * 4.0).sin()).clamp(20.0, 70.0)
                            } else {
                                (130.0 + 48.0 * nz + 10.0 * nx).clamp(90.0, 210.0)
                            }
                        } else if in_torso {
                            let tx = (fx - head_cx) / 34.0;
                            (62.0 + 20.0 * (1.0 - tx * tx).max(0.0)).clamp(40.0, 95.0)
                        } else {
                            let yaw = ((fx - cx) / focal).atan() + rot_angle;
                            let pitch = ((fy - cy) / focal).atan();
                            let u = yaw * 14.0;
                            let v_coord = pitch * 14.0;
                            let world = 0.5
                                + 0.24 * (u * 1.1).sin() * (v_coord * 1.3).cos()
                                + 0.16 * (u * 2.7 + v_coord * 0.8).sin()
                                + 0.08 * (u * 5.3).cos();
                            world.clamp(0.0, 1.0) * 185.0 + 30.0
                        };
                        if noise_seed != 0 {
                            let h = (x
                                .wrapping_mul(374761393)
                                .wrapping_add(y.wrapping_mul(668265263))
                                .wrapping_add(noise_seed.wrapping_mul(1442695041)))
                                >> 29;
                            v = (v + (h as f32 - 3.5) * 0.55).clamp(0.0, 255.0);
                        }
                        let b = v.round() as u8;
                        let idx = ((y * width + x) * 4) as usize;
                        data[idx] = b;
                        data[idx + 1] = b;
                        data[idx + 2] = b;
                        data[idx + 3] = 255;
                    }
                }
                RawFrame {
                    captured_at,
                    rate: crate::replay::config::Rate { num: 30, den: 1 },
                    width,
                    height,
                    data,
                    format: Pixel::RGBA,
                    color_range: crate::video::types::ColorRange::Full,
                }
            };

        let guard85 = crate::video::gpu::FfxFrameGenParams {
            artifact_guard: 0.85,
            ..Default::default()
        };
        let s1 = make_smooth_head_rot(300_000, 0.0, (0.0, 0.0), 1);
        let s2 = make_smooth_head_rot(333_333, 0.185, (4.0, 2.0), 2);
        let s_gt = make_smooth_head_rot(316_666, 0.0925, (2.0, 1.0), 0);

        let _ = render(
            &mut renderer,
            &s1,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                params: guard85,
            },
        );
        let px_smooth = render(
            &mut renderer,
            &s2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                params: guard85,
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let smooth_info = renderer.last_framegen_run().unwrap();

        let mut sh_err = 0u64;
        let mut sh_cnt = 0u64;
        let mut sh_edge_err = 0u64;
        let mut sh_edge_cnt = 0u64;
        let mut sh_halo_err = 0u64;
        let mut sh_halo_raw = 0u64;
        let mut sh_halo_cnt = 0u64;
        let head_cx_gt = width as f32 * 0.5 + 2.0;
        let head_cy_gt = 175.0 + 1.0;
        for gt_y in 140..208u32 {
            let gl_y = height - 1 - gt_y;
            for x in 245..399u32 {
                let dx = x as f32 - head_cx_gt;
                let dy = gt_y as f32 - head_cy_gt;
                let dist = (dx * dx + dy * dy).sqrt();
                let got = px_smooth[((gl_y * width + x) * 4) as usize] as i32;
                let gt = s_gt.data[((gt_y * width + x) * 4) as usize] as i32;
                let raw = s2.data[((gt_y * width + x) * 4) as usize] as i32;
                let e = (got - gt).unsigned_abs() as u64;
                if dist <= 20.5 {
                    sh_err += e;
                    sh_cnt += 1;
                }
                if (17.0..=25.0).contains(&dist) {
                    sh_edge_err += e;
                    sh_edge_cnt += 1;
                }
                if (24.0..=70.0).contains(&dist) && gt_y < 194 {
                    sh_halo_err += e;
                    sh_halo_raw += (raw - gt).unsigned_abs() as u64;
                    sh_halo_cnt += 1;
                }
            }
        }
        let sh_mae = sh_err as f64 / sh_cnt.max(1) as f64;
        let sh_edge_mae = sh_edge_err as f64 / sh_edge_cnt.max(1) as f64;
        let sh_halo_mae = sh_halo_err as f64 / sh_halo_cnt.max(1) as f64;
        let sh_halo_raw_mae = sh_halo_raw as f64 / sh_halo_cnt.max(1) as f64;
        assert!(
            !smooth_info.last_scene_cut,
            "Smooth round head spin at 85% guard should interpolate cleanly ({smooth_info:?})"
        );
        assert!(
            sh_mae < 6.0,
            "Smooth-shaded round character head must stay crisp during fast spin (sh_mae={sh_mae:.2})"
        );
        assert!(
            sh_edge_mae < 14.0,
            "Curved head silhouette ring must stay clean without tearing (sh_edge_mae={sh_edge_mae:.2})"
        );
        assert!(
            sh_halo_mae < 10.0 && sh_halo_mae < sh_halo_raw_mae * 0.30,
            "Halo around round head must stay clean (sh_halo_mae={sh_halo_mae:.2}, raw={sh_halo_raw_mae:.2})"
        );

        // Verify zero 8x8 blockiness spikes around the curved head/shoulder silhouette:
        // pixel gradients on 8px gridlines (`% 8 == 7`) must stay close to interior gradients (`% 8 == 3`).
        let mut on_grid_sum = 0.0f64;
        let mut on_grid_cnt = 0u64;
        let mut off_grid_sum = 0.0f64;
        let mut off_grid_cnt = 0u64;
        for gt_y in 132..244u32 {
            let gl_y = height - 1 - gt_y;
            let gl_yn = height - 1 - (gt_y + 1);
            for x in 236..404u32 {
                let c = px_smooth[((gl_y * width + x) * 4) as usize] as f64;
                let cx = px_smooth[((gl_y * width + (x + 1)) * 4) as usize] as f64;
                let cy = px_smooth[((gl_yn * width + x) * 4) as usize] as f64;
                let gx = (cx - c).abs();
                let gy = (cy - c).abs();
                if x % 8 == 7 {
                    on_grid_sum += gx;
                    on_grid_cnt += 1;
                } else if x % 8 == 3 {
                    off_grid_sum += gx;
                    off_grid_cnt += 1;
                }
                if gt_y % 8 == 7 {
                    on_grid_sum += gy;
                    on_grid_cnt += 1;
                } else if gt_y % 8 == 3 {
                    off_grid_sum += gy;
                    off_grid_cnt += 1;
                }
            }
        }
        let blockiness_8x8 = (on_grid_sum / on_grid_cnt.max(1) as f64)
            / (off_grid_sum / off_grid_cnt.max(1) as f64).max(1e-6);
        assert!(
            blockiness_8x8 < 1.15,
            "Interpolated silhouette must not exhibit 8x8 block boundary seams (blockiness_8x8={blockiness_8x8:.3})"
        );

        // Verify zero floating +-0.5*|mv| (~48px) silhouette-rim echo aura left & right of the head.
        let mut echo_errs: Vec<u32> = Vec::new();
        for gt_y in 154..194u32 {
            let gl_y = height - 1 - gt_y;
            for x in (244..266u32).chain(380..402u32) {
                let got = px_smooth[((gl_y * width + x) * 4) as usize] as i32;
                let gt = s_gt.data[((gt_y * width + x) * 4) as usize] as i32;
                echo_errs.push((got - gt).unsigned_abs());
            }
        }
        echo_errs.sort_unstable();
        let echo_p95 = echo_errs[(echo_errs.len() * 95) / 100];
        assert!(
            echo_p95 < 20,
            "Outer +-0.5*|mv| halo must not show floating silhouette-rim echo aura (echo_p95={echo_p95})"
        );

        renderer.destroy(&gl);
        painter.destroy();
    }

    #[test]
    #[ignore = "opt-in Mesa software EGL readback; set LIBGL_ALWAYS_SOFTWARE=1 EGL_PLATFORM=surfaceless"]
    fn ffx_framegen_preserves_thin_semitransparent_ui_reticle_and_walking_legs() {
        let width = 640u32;
        let height = 360u32;
        let egl = software_gl::SoftwareGl::new(width as i32, height as i32);
        let gl = make_test_gl_arc(&egl);
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);

        let output = (width as f32, height as f32);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(output.0, output.1));
        let render = |renderer: &mut CrtFilterRenderer,
                      frame: &RawFrame,
                      req: FrameGenPaintRequest|
         -> Vec<u8> {
            renderer.framegen_next_paint = Some(req);
            let area = renderer.draw_passthrough(
                &gl,
                &painter,
                Some(frame),
                &PassthroughDrawRequest {
                    widget_rect: rect,
                    fallback_texture: None,
                    resolution: (frame.width, frame.height),
                    output_size: output,
                    background_color: [0.0, 0.0, 0.0],
                    horizontal_stretch: 1.0,
                    vibrance: 1.0,
                    scaler_filter: ScalerFilter::Bilinear as u8,
                    fsr1_sharpness: super::super::DEFAULT_FSR1_SHARPNESS,
                    border_crop: [0.0, 0.0, 0.0, 0.0],
                    scan_color: ScanColorAdjustments::default(),
                    deinterlace: DeinterlaceSettings::default(),
                    median: MedianSettings::default(),
                    fft: FftFilterRequest::default(),
                    post_effects: PostEffectsInput::default(),
                    time: 0.0,
                    mouse: SoftwareMouseOverlay::default(),
                    skip_popup: false,
                },
            );
            read_framebuffer_pixels_raw(&gl, area).unwrap().0
        };

        // 1. Panning map UI with a thin 3px semi-transparently outlined circular reticle at center
        //    and a 1-frame popping green banner pill at bottom-left (`f1`: absent, `f2`: present).
        let make_map_frame = |captured_at: i64,
                              shift_x: f32,
                              shift_y: f32,
                              show_pill: bool|
         -> RawFrame {
            let mut data = vec![0u8; (width * height * 4) as usize];
            let cx = width as f32 * 0.5;
            let cy = height as f32 * 0.5;
            for y in 0..height {
                for x in 0..width {
                    let wx = x as f32 - shift_x;
                    let wy = y as f32 - shift_y;
                    // Textured green map with crisp diagonal & curved white roads.
                    let wave = (wx * 0.045).sin() * (wy * 0.045).cos();
                    let road_d1 = ((wx * 0.55 - wy * 0.83 + 45.0).rem_euclid(140.0) - 70.0).abs();
                    let road_d2 = ((wx * 0.85 + wy * 0.52 - 20.0).rem_euclid(160.0) - 80.0).abs();
                    let mut rgb = if road_d1 < 6.0 || road_d2 < 4.5 {
                        [242.0f32, 245.0, 238.0]
                    } else {
                        [
                            115.0 + 18.0 * wave,
                            188.0 + 14.0 * wave,
                            140.0 + 14.0 * wave,
                        ]
                    };

                    // Semi-transparent dark top header bar (`y = 0..56`) with a 1px bottom
                    // divider line (`y = 55`) over the panning map and crisp stationary white
                    // glyph strokes (`y = 18..32`, `x = 180..460`) mimicking PS5 map tabs
                    // (`JASON & LUCIA | MAP | BRIEF | PROGRESS`).
                    if y < 56 {
                        rgb = [
                            rgb[0] * 0.22 + 34.0 * 0.78,
                            rgb[1] * 0.22 + 38.0 * 0.78,
                            rgb[2] * 0.22 + 56.0 * 0.78,
                        ];
                        if y == 55 {
                            rgb = [22.0, 26.0, 38.0];
                        } else if (18..32).contains(&y)
                            && (180..460).contains(&x)
                            && ((x - 180) % 9 < 3 || ((y == 18 || y == 31) && (x - 180) % 9 < 6))
                        {
                            rgb = [244.0, 246.0, 248.0];
                        }
                    }

                    // Stationary 1-frame popping green banner pill at bottom-left (`x=24..210, y=308..338`).
                    if show_pill && (24..210).contains(&x) && (308..338).contains(&y) {
                        rgb = [14.0, 128.0, 88.0];
                    }

                    // Stationary thin circular reticle at screen center with semi-transparent dark outline
                    // + 3px bright white core (4 segmented arcs, just like the PS5 map cursor!).
                    let dx = x as f32 - cx;
                    let dy = y as f32 - cy;
                    let r = (dx * dx + dy * dy).sqrt();
                    let in_arc = dx.abs() > 5.0 || dy.abs() > 5.0;
                    if in_arc && (r - 22.0).abs() <= 2.6 {
                        if (r - 22.0).abs() <= 1.2 {
                            rgb = [245.0, 248.0, 245.0];
                        } else {
                            // 55%-alpha dark outline over moving map
                            rgb = [rgb[0] * 0.45, rgb[1] * 0.45, rgb[2] * 0.45];
                        }
                    }

                    let idx = ((y * width + x) * 4) as usize;
                    data[idx] = rgb[0].round().clamp(0.0, 255.0) as u8;
                    data[idx + 1] = rgb[1].round().clamp(0.0, 255.0) as u8;
                    data[idx + 2] = rgb[2].round().clamp(0.0, 255.0) as u8;
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                captured_at,
                rate: crate::replay::config::Rate { num: 30, den: 1 },
                width,
                height,
                data,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            }
        };

        let m1 = make_map_frame(100_000, 0.0, 0.0, false);
        let m2 = make_map_frame(133_333, -24.0, -20.0, true);
        let m_gt = make_map_frame(116_666, -12.0, -10.0, false);
        let _ = render(
            &mut renderer,
            &m1,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                ..Default::default()
            },
        );
        let px_map_mid = render(
            &mut renderer,
            &m2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        assert!(
            !renderer.last_framegen_run().unwrap().last_scene_cut,
            "Map pan with reticle, translucent top bar, and popping pill should interpolate cleanly"
        );

        // Reticle white core across all 4 cardinal arcs must stay bright and intact.
        let sample_rgb = |buf: &[u8], x: u32, gt_y: u32| -> [i32; 3] {
            let gl_y = height - 1 - gt_y;
            let idx = ((gl_y * width + x) * 4) as usize;
            [buf[idx] as i32, buf[idx + 1] as i32, buf[idx + 2] as i32]
        };
        for (label, ax, ay) in [
            ("left", width / 2 - 22, height / 2),
            ("right", width / 2 + 22, height / 2),
            ("top", width / 2, height / 2 - 22),
            ("bottom", width / 2, height / 2 + 22),
        ] {
            let arc = sample_rgb(&px_map_mid, ax, ay);
            let arc_lum = (arc[0] + arc[1] + arc[2]) / 3;
            assert!(
                arc_lum > 205,
                "Thin stationary reticle {label} arc must stay crisp and locked (arc={arc:?})"
            );
        }
        // Hollow interior of the reticle (`r <= 14px`) must smoothly reconstruct the panning map
        // without cloned reticle arc fragments, green holes, or double-arc ghost blobs.
        let mut inner_err = 0u64;
        let mut inner_cnt = 0u64;
        let cx_i = (width / 2) as i32;
        let cy_i = (height / 2) as i32;
        for gt_y in (height / 2 - 14)..=(height / 2 + 14) {
            for x in (width / 2 - 14)..=(width / 2 + 14) {
                let dx = x as i32 - cx_i;
                let dy = gt_y as i32 - cy_i;
                if dx * dx + dy * dy <= 14 * 14 {
                    let got = sample_rgb(&px_map_mid, x, gt_y);
                    let idx = ((gt_y * width + x) * 4) as usize;
                    let gt = [
                        m_gt.data[idx] as i32,
                        m_gt.data[idx + 1] as i32,
                        m_gt.data[idx + 2] as i32,
                    ];
                    inner_err += ((got[0] - gt[0]).unsigned_abs()
                        + (got[1] - gt[1]).unsigned_abs()
                        + (got[2] - gt[2]).unsigned_abs()) as u64;
                    inner_cnt += 3;
                }
            }
        }
        let inner_mae = inner_err as f64 / inner_cnt.max(1) as f64;
        assert!(
            inner_mae < 18.0,
            "Hollow reticle interior must cleanly interpolate the moving map without ghost blobs or cloned arcs (inner_mae={inner_mae:.2})"
        );
        // Semi-transparent dark top header bar must NOT have white text cloned into empty header
        // rows above (`y = 2..14`) or below (`y = 36..50`) the stationary text (`y = 18..32`),
        // nor bright map grass streaks leaking into the bar interior.
        let mut top_bar_ghost_px = 0u32;
        for gt_y in (2..14u32).chain(36..50u32) {
            for x in 170..470u32 {
                let rgb = sample_rgb(&px_map_mid, x, gt_y);
                let lum = (rgb[0] + rgb[1] + rgb[2]) / 3;
                if lum > 115 {
                    top_bar_ghost_px += 1;
                }
            }
        }
        assert!(
            top_bar_ghost_px == 0,
            "Stationary UI text on translucent top bar must never be cloned into adjacent empty bar rows (top_bar_ghost_px={top_bar_ghost_px})"
        );
        // Header text strokes themselves must stay crisp and bright.
        let mut header_stroke_lum_sum = 0i64;
        let mut header_stroke_cnt = 0i64;
        for step in 0..30u32 {
            let x = 181 + step * 9;
            let rgb = sample_rgb(&px_map_mid, x, 25);
            header_stroke_lum_sum += ((rgb[0] + rgb[1] + rgb[2]) / 3) as i64;
            header_stroke_cnt += 1;
        }
        let header_stroke_lum = header_stroke_lum_sum as f64 / header_stroke_cnt.max(1) as f64;
        assert!(
            header_stroke_lum > 215.0,
            "Stationary header UI text strokes must stay crisp and bright (header_stroke_lum={header_stroke_lum:.1})"
        );
        // Check that popping green pill at `y = 308..338` was NOT dragged down to `y = 344..352`
        // (dark green pill has R < 40, whereas pale map grass/road has R > 95).
        let mut leaked_pill_px = 0u32;
        for gt_y in 344..352u32 {
            for x in 40..195u32 {
                let rgb = sample_rgb(&px_map_mid, x, gt_y);
                if rgb[0] < 70 {
                    leaked_pill_px += 1;
                }
            }
        }
        assert!(
            leaked_pill_px < 20,
            "Pop-in UI pill must not be dragged outside its screen box (leaked_pill_px={leaked_pill_px})"
        );

        // 2. Perspective walking character test: top half (sky/trees) moves fast horizontally (+36px
        //    at 360p ~= +108px at 1080p), bottom half (road) moves slower with perspective (+14, +5),
        //    and a narrow 28px-wide grey walking leg moves slowly (-3, +3) with luminance close to
        //    the road.
        let make_walk_frame = |captured_at: i64, step: f32| -> RawFrame {
            let mut data = vec![0u8; (width * height * 4) as usize];
            for y in 0..height {
                for x in 0..width {
                    let yf = y as f32;
                    let xf = x as f32;
                    // Depth-varying horizontal background motion: +36px in upper sky/trees -> +14px on lower road.
                    let t_depth = ((yf - 110.0) / 220.0).clamp(0.0, 1.0);
                    let bg_vx = 36.0 * (1.0 - t_depth) + 14.0 * t_depth;
                    let bg_vy = 5.0 * t_depth;
                    let sx = xf - bg_vx * step;
                    let sy = yf - bg_vy * step;
                    let bg_tex = 115.0
                        + 34.0 * (sx * 0.032).sin() * (sy * 0.045).cos()
                        + 20.0 * (sx * 0.075 + sy * 0.06).sin()
                        + 12.0 * (sx * 0.16 - sy * 0.14).cos();

                    // Narrow 28px-wide walking leg at `x = 306..334, y = 180..356`, moving (-3, +3).
                    let leg_cx = 320.0 - 3.0 * step;
                    let in_leg = (xf - leg_cx).abs() < 14.0 && (180.0..356.0).contains(&yf);
                    let v = if in_leg {
                        // Smoothly shaded grey pant leg (similar average brightness to road!) + bright white sock near ankle.
                        if yf >= 332.0 {
                            235.0
                        } else {
                            let cyl = 1.0 - ((xf - leg_cx) / 14.0).powi(2);
                            (105.0 + 38.0 * cyl + 6.0 * ((yf - 3.0 * step) * 0.15).sin())
                                .clamp(0.0, 255.0)
                        }
                    } else {
                        bg_tex.clamp(25.0, 230.0)
                    };
                    let u = v.round() as u8;
                    let idx = ((y * width + x) * 4) as usize;
                    data[idx] = u;
                    data[idx + 1] = u;
                    data[idx + 2] = u;
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                captured_at,
                rate: crate::replay::config::Rate { num: 30, den: 1 },
                width,
                height,
                data,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            }
        };

        renderer.framegen.reset_history();
        let w1 = make_walk_frame(300_000, 0.0);
        let w2 = make_walk_frame(333_333, 1.0);
        let w_gt = make_walk_frame(316_666, 0.5);
        let _ = render(
            &mut renderer,
            &w1,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                ..Default::default()
            },
        );
        let px_walk_mid = render(
            &mut renderer,
            &w2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        assert!(
            !renderer.last_framegen_run().unwrap().last_scene_cut,
            "Perspective walking scene should interpolate cleanly"
        );

        let mut leg_err = 0u64;
        let mut leg_cnt = 0u64;
        for gt_y in 200..346u32 {
            for x in 311..326u32 {
                let got = sample_rgb(&px_walk_mid, x, gt_y)[0];
                let gt = w_gt.data[((gt_y * width + x) * 4) as usize] as i32;
                leg_err += (got - gt).unsigned_abs() as u64;
                leg_cnt += 1;
            }
        }
        let leg_mae = leg_err as f64 / leg_cnt.max(1) as f64;
        assert!(
            leg_mae < 12.0,
            "Narrow walking leg must not be shredded by sky velocity probes or global hole fill (leg_mae={leg_mae:.2})"
        );

        // 3. Smooth shadowed dark torso + bobbing bald head under fast horizontal pan (-28px at
        //    360p ~= -84px at 1080p): verifies (a) wide smooth shadow interiors inside the torso
        //    do not leak fast background velocity onto the shirt, and (b) disoccluded background
        //    just outside the head silhouette does not pick up a fake half-speed smear halo.
        let make_jog_frame = |captured_at: i64, step: f32| -> RawFrame {
            let mut data = vec![0u8; (width * height * 4) as usize];
            for y in 0..height {
                for x in 0..width {
                    let xf = x as f32;
                    let yf = y as f32;
                    let bg_x = xf + 28.0 * step;
                    let bg_r = (135.0
                        + 45.0 * (bg_x * 0.045).sin() * (yf * 0.035).cos()
                        + 30.0 * (bg_x * 0.11 + yf * 0.05).sin())
                    .clamp(35.0, 230.0);
                    let bg_g = (120.0
                        + 35.0 * (bg_x * 0.04 + yf * 0.05).cos()
                        + 25.0 * (bg_x * 0.09).sin())
                    .clamp(35.0, 220.0);
                    let bg_b = (95.0 + 30.0 * (bg_x * 0.055 - yf * 0.04).sin()).clamp(30.0, 210.0);

                    let hx = 280.0 - 2.0 * step;
                    let hy = 135.0 - 2.0 * step;
                    let in_head = ((xf - hx) / 22.0).powi(2) + ((yf - hy) / 28.0).powi(2) <= 1.0;
                    let in_torso = (xf - hx).abs() <= 54.0 && (164.0..340.0).contains(&yf);

                    let (r, g, b) = if in_head {
                        let lit = (1.0 - ((xf - (hx + 6.0)) / 28.0).powi(2)).clamp(0.0, 1.0);
                        (
                            (130.0 + 55.0 * lit).clamp(0.0, 255.0),
                            (95.0 + 42.0 * lit).clamp(0.0, 255.0),
                            (74.0 + 32.0 * lit).clamp(0.0, 255.0),
                        )
                    } else if in_torso {
                        // Smooth dark-grey shirt with a shifting tree shadow band across the back.
                        let sh_x = xf - (hx - 14.0) + 10.0 * step;
                        let shadow = if sh_x.abs() < 20.0 { 0.72 } else { 1.0 };
                        let shade = (78.0 + 6.0 * (yf * 0.04).sin()) * shadow;
                        (shade, shade + 2.0, shade + 8.0)
                    } else {
                        (bg_r, bg_g, bg_b)
                    };
                    let idx = ((y * width + x) * 4) as usize;
                    data[idx] = r.round() as u8;
                    data[idx + 1] = g.round() as u8;
                    data[idx + 2] = b.round() as u8;
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                captured_at,
                rate: crate::replay::config::Rate { num: 30, den: 1 },
                width,
                height,
                data,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            }
        };

        renderer.framegen.reset_history();
        let j1 = make_jog_frame(400_000, 0.0);
        let j2 = make_jog_frame(433_333, 1.0);
        let j_gt = make_jog_frame(416_666, 0.5);
        let _ = render(
            &mut renderer,
            &j1,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: false,
                ..Default::default()
            },
        );
        let px_jog_mid = render(
            &mut renderer,
            &j2,
            FrameGenPaintRequest {
                enabled: true,
                show_interpolated: true,
                ..Default::default()
            },
        );
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        assert!(
            !renderer.last_framegen_run().unwrap().last_scene_cut,
            "Jogging character under fast pan should interpolate cleanly"
        );

        let mut torso_bad_px = 0u32;
        for gt_y in 184..320u32 {
            for x in 242..316u32 {
                let rgb = sample_rgb(&px_jog_mid, x, gt_y);
                let gi = ((gt_y * width + x) * 4) as usize;
                let dr = (rgb[0] - j_gt.data[gi] as i32).abs();
                let dg = (rgb[1] - j_gt.data[gi + 1] as i32).abs();
                let db = (rgb[2] - j_gt.data[gi + 2] as i32).abs();
                if dr.max(dg).max(db) > 36 {
                    torso_bad_px += 1;
                }
            }
        }
        assert!(
            torso_bad_px < 40,
            "Smooth shadowed torso must not leak background patches (torso_bad_px={torso_bad_px})"
        );

        let mut right_halo_err = 0u64;
        let mut right_halo_cnt = 0u64;
        for gt_y in 112..156u32 {
            for x in 306..328u32 {
                let rgb = sample_rgb(&px_jog_mid, x, gt_y);
                let gi = ((gt_y * width + x) * 4) as usize;
                let e = ((rgb[0] - j_gt.data[gi] as i32).abs()
                    + (rgb[1] - j_gt.data[gi + 1] as i32).abs()
                    + (rgb[2] - j_gt.data[gi + 2] as i32).abs()) as u64;
                right_halo_err += e;
                right_halo_cnt += 3;
            }
        }
        let right_halo_mae = right_halo_err as f64 / right_halo_cnt.max(1) as f64;
        assert!(
            right_halo_mae < 14.0,
            "Disoccluded background right beside head silhouette must not suffer fake half-speed smear halo (right_halo_mae={right_halo_mae:.2})"
        );

        renderer.destroy(&gl);
        painter.destroy();
    }

    #[test]
    #[ignore = "requires software OpenGL/EGL (Mesa llvmpipe)"]
    fn ffx_framegen_clean_menu_selector_snaps_and_cloud_spin_silhouette() {
        let width = 640u32;
        let height = 360u32;
        let egl = software_gl::SoftwareGl::new(width as i32, height as i32);
        let gl = make_test_gl_arc(&egl);
        let mut painter = egui_glow::Painter::new(gl.clone(), "", None).unwrap();
        let mut renderer = CrtFilterRenderer::new(&gl);
        let output = (width as f32, height as f32);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(output.0, output.1));

        let render =
            |renderer: &mut CrtFilterRenderer, frame: &RawFrame, show_interp: bool| -> Vec<u8> {
                renderer.framegen_next_paint = Some(FrameGenPaintRequest {
                    enabled: true,
                    show_interpolated: show_interp,
                    params: super::super::FfxFrameGenParams::default(),
                });
                let area = renderer.draw_passthrough(
                    &gl,
                    &painter,
                    Some(frame),
                    &PassthroughDrawRequest {
                        widget_rect: rect,
                        fallback_texture: None,
                        resolution: (width, height),
                        output_size: output,
                        background_color: [0.0, 0.0, 0.0],
                        horizontal_stretch: 1.0,
                        vibrance: 1.0,
                        scaler_filter: ScalerFilter::Bilinear as u8,
                        fsr1_sharpness: super::super::DEFAULT_FSR1_SHARPNESS,
                        border_crop: [0.0; 4],
                        scan_color: ScanColorAdjustments::default(),
                        deinterlace: DeinterlaceSettings::default(),
                        median: MedianSettings::default(),
                        fft: FftFilterRequest::default(),
                        post_effects: PostEffectsInput::default(),
                        time: 0.0,
                        mouse: SoftwareMouseOverlay::default(),
                        skip_popup: false,
                    },
                );
                read_framebuffer_pixels_raw(&gl, area).unwrap().0
            };

        // Scenario 1 & 2: Pause menu with 5 stacked rows (row pitch = 48px), static text strokes
        // inside each row, AND a softly animating/drifting blurred bokeh backdrop on the right 65%
        // of the screen (matching real pause menus). Moving the bright white highlight bar +48px
        // (adjacent step) OR wrapping -192px (bottom -> top) must snap cleanly to crisp `curr`
        // without mid-way ghost trails or half-rendered white/gray bars, while an idle menu pair
        // with only gentle bokeh drift stays in active framegen without false fallback.
        let make_menu = |captured_at: i64, active_row: u32, bokeh_phase: f32| -> RawFrame {
            let mut data = vec![0u8; (width * height * 4) as usize];
            for y in 0..height {
                for x in 0..width {
                    let fx = x as f32;
                    let fy = y as f32;
                    let b1 = (0.5
                        + 0.5 * ((fx - 360.0) * 0.014).sin() * ((fy - 160.0) * 0.016).cos())
                    .powf(2.0);
                    let b2 = (0.5
                        + 0.5 * ((fx - 500.0) * 0.019).cos() * ((fy - 220.0) * 0.013).sin())
                    .powf(2.0);
                    // Gentle pause-menu bokeh intensity pulse (~3x real PS5 pause-menu backdrop drift)
                    let pulse1 = 1.0 + 0.018 * bokeh_phase;
                    let pulse2 = 1.0 - 0.015 * bokeh_phase;
                    let mut rgb = [
                        (34.0 + 70.0 * b1 * pulse1 + 22.0 * b2 * pulse2).clamp(0.0, 255.0) as u8,
                        (28.0 + 38.0 * b1 * pulse1 + 52.0 * b2 * pulse2).clamp(0.0, 255.0) as u8,
                        (46.0 + 62.0 * b1 * pulse1 + 68.0 * b2 * pulse2).clamp(0.0, 255.0) as u8,
                    ];
                    // Left menu sidebar panel (x = 24..240)
                    if (24..240).contains(&x) {
                        rgb = [40, 38, 52];
                        let row_top = 48 + active_row * 48;
                        let in_bar = (36..228).contains(&x) && (row_top..row_top + 36).contains(&y);
                        if in_bar {
                            let grad = 245i32 - ((x - 36) as i32 * 55 / 192);
                            let v = grad.clamp(180, 250) as u8;
                            rgb = [v, v, v];
                        }
                        // Crisp horizontal/vertical glyph strokes on every menu row
                        for row in 0..5u32 {
                            let ty = 48 + row * 48 + 12;
                            if (ty..ty + 12).contains(&y) && (56..152).contains(&x) {
                                let glyph =
                                    ((x - 56) % 10 < 3) || (y == ty + 5 && (x - 56) % 10 < 7);
                                if glyph {
                                    rgb = if row == active_row {
                                        [24, 24, 28]
                                    } else {
                                        [238, 238, 244]
                                    };
                                }
                            }
                        }
                    }
                    let idx = ((y * width + x) * 4) as usize;
                    data[idx] = rgb[0];
                    data[idx + 1] = rgb[1];
                    data[idx + 2] = rgb[2];
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                captured_at,
                rate: crate::replay::config::Rate { num: 30, den: 1 },
                width,
                height,
                data,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            }
        };

        // Idle pause menu (same active row, subtle bokeh drift only) must not false-trigger fallback.
        let mi1 = make_menu(60_000, 1, 0.0);
        let mi2 = make_menu(93_333, 1, 1.0);
        let _ = render(&mut renderer, &mi1, false);
        let _ = render(&mut renderer, &mi2, true);
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let idle_info = renderer.last_framegen_run().unwrap();
        assert!(
            !idle_info.last_scene_cut,
            "Idle pause menu with subtle background drift must not false-trigger fallback ({idle_info:?})"
        );

        // Scenario 1: Adjacent row jump over animated bokeh backdrop (row 1 -> row 2, dy = +48 px)
        renderer.framegen.reset_history();
        let m1 = make_menu(100_000, 1, 1.0);
        let m2 = make_menu(133_333, 2, 2.0);
        let _ = render(&mut renderer, &m1, false);
        let px_step = render(&mut renderer, &m2, true);
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let step_info = renderer.last_framegen_run().unwrap();
        let mut step_err = 0u64;
        let mut step_cnt = 0u64;
        for y in 40..280u32 {
            let gl_y = height - 1 - y;
            for x in 24..240u32 {
                for ch in 0..3usize {
                    let got = px_step[((gl_y * width + x) * 4) as usize + ch] as i32;
                    let exp = m2.data[((y * width + x) * 4) as usize + ch] as i32;
                    step_err += (got - exp).unsigned_abs() as u64;
                    step_cnt += 1;
                }
            }
        }
        let step_mae = step_err as f64 / step_cnt as f64;
        assert!(
            step_info.last_scene_cut && step_mae < 1.0,
            "Static menu selector step over animated backdrop must snap cleanly without ghost trails (info={step_info:?}, step_mae={step_mae:.2})"
        );

        // Scenario 2: Out-of-range wrap-around flip over animated bokeh backdrop (row 4 -> row 0)
        renderer.framegen.reset_history();
        let mw1 = make_menu(200_000, 4, 2.0);
        let mw2 = make_menu(233_333, 0, 3.0);
        let _ = render(&mut renderer, &mw1, false);
        let px_wrap = render(&mut renderer, &mw2, true);
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let wrap_info = renderer.last_framegen_run().unwrap();
        let mut wrap_err = 0u64;
        let mut wrap_cnt = 0u64;
        for y in 40..280u32 {
            let gl_y = height - 1 - y;
            for x in 24..240u32 {
                for ch in 0..3usize {
                    let got = px_wrap[((gl_y * width + x) * 4) as usize + ch] as i32;
                    let exp = mw2.data[((y * width + x) * 4) as usize + ch] as i32;
                    wrap_err += (got - exp).unsigned_abs() as u64;
                    wrap_cnt += 1;
                }
            }
        }
        let wrap_mae = wrap_err as f64 / wrap_cnt as f64;
        assert!(
            wrap_info.last_scene_cut && wrap_mae < 1.0,
            "Wrap-around menu selector flip over animated backdrop must snap cleanly (info={wrap_info:?}, wrap_mae={wrap_mae:.2})"
        );

        // Scenario 3: Fast camera spin (-72 px/frame) across bright clipped-white clouds + vertical
        // wooden pole behind a stationary dark-haired character head: verifies zero bogus `(0, 0)`
        // cloud islands / pole squiggles and zero dilated hair-side tumors!
        renderer.framegen.reset_history();
        let make_cloud_pole_spin = |captured_at: i64, shift_x: f32| -> RawFrame {
            let mut data = vec![0u8; (width * height * 4) as usize];
            let head_cx = 220.0f32;
            let head_cy = 232.0f32;
            let head_rx = 42.0f32;
            let head_ry = 52.0f32;
            let pole_x = 396.0 + shift_x;
            for y in 0..height {
                for x in 0..width {
                    let fx = x as f32;
                    let fy = y as f32;
                    let sx = fx - shift_x;
                    // Textured sky with a large bright clipped-white cloud core (x_world in 390..540)
                    let cloud_dx = (sx - 465.0) / 88.0;
                    let cloud_dy = (fy - 165.0) / 72.0;
                    let cloud_core = (1.0 - (cloud_dx * cloud_dx + cloud_dy * cloud_dy)).max(0.0);
                    let ripple = 0.5
                        + 0.25 * (sx * 0.045).sin() * (fy * 0.055).cos()
                        + 0.15 * (sx * 0.11 + fy * 0.08).cos();
                    let sky_l = (0.48 + 0.30 * ripple + 0.95 * cloud_core).clamp(0.0, 1.0);
                    let mut rgb = [
                        (sky_l * 255.0).round() as u8,
                        ((sky_l * 0.985) * 255.0).round() as u8,
                        ((sky_l * 0.94 + (1.0 - sky_l) * 0.18).clamp(0.0, 1.0) * 255.0).round()
                            as u8,
                    ];

                    // Vertical wooden porch pole moving with the spinning background
                    if (fx - pole_x).abs() <= 11.0 {
                        let t = 1.0 - ((fx - pole_x).abs() / 11.0);
                        rgb = [
                            (78.0 + 48.0 * t) as u8,
                            (48.0 + 28.0 * t) as u8,
                            (28.0 + 16.0 * t) as u8,
                        ];
                    }

                    // Stationary dark-haired character head + shoulders in front of the sky
                    let hx = (fx - head_cx) / head_rx;
                    let hy = (fy - head_cy) / head_ry;
                    let in_head = (hx * hx + hy * hy) <= 1.0;
                    let in_shoulders = (fx - head_cx).abs() <= 68.0 && fy >= head_cy + 40.0;
                    if in_head || in_shoulders {
                        let strand = 0.5 + 0.5 * (fx * 0.35 + fy * 0.15).sin();
                        rgb = [
                            (24.0 + 16.0 * strand) as u8,
                            (20.0 + 12.0 * strand) as u8,
                            (22.0 + 12.0 * strand) as u8,
                        ];
                    }

                    let idx = ((y * width + x) * 4) as usize;
                    data[idx] = rgb[0];
                    data[idx + 1] = rgb[1];
                    data[idx + 2] = rgb[2];
                    data[idx + 3] = 255;
                }
            }
            RawFrame {
                captured_at,
                rate: crate::replay::config::Rate { num: 30, den: 1 },
                width,
                height,
                data,
                format: Pixel::RGBA,
                color_range: crate::video::types::ColorRange::Full,
            }
        };

        let c1 = make_cloud_pole_spin(300_000, 0.0);
        let c2 = make_cloud_pole_spin(333_333, -72.0);
        let c_gt = make_cloud_pole_spin(316_666, -36.0);
        let _ = render(&mut renderer, &c1, false);
        let px_cloud = render(&mut renderer, &c2, true);
        unsafe {
            renderer.flush_framegen_scd_sync(&gl);
        }
        let cloud_info = renderer.last_framegen_run().unwrap();
        assert!(
            !cloud_info.last_scene_cut,
            "72px/frame cloud+pole spin must stay in active framegen mode ({cloud_info:?})"
        );

        let region_mae = |x0: u32, x1: u32, y0: u32, y1: u32| -> f64 {
            let mut sum = 0u64;
            let mut cnt = 0u64;
            for y in y0..y1 {
                let gl_y = height - 1 - y;
                for x in x0..x1 {
                    for ch in 0..3usize {
                        let got = px_cloud[((gl_y * width + x) * 4) as usize + ch] as i32;
                        let exp = c_gt.data[((y * width + x) * 4) as usize + ch] as i32;
                        sum += (got - exp).unsigned_abs() as u64;
                        cnt += 1;
                    }
                }
            }
            sum as f64 / cnt.max(1) as f64
        };

        // 1. Bright clipped-white cloud region right of the interpolated pole (no `(0, 0)` squiggle!)
        let cloud_mae = region_mae(385, 500, 100, 230);
        // 2. Interpolated wooden pole position (x = 349..371) stays solid and sharp
        let pole_mae = region_mae(349, 371, 60, 260);
        // 3. Disoccluded sky immediately to the right of Lucia's hair (x = 266..320, y = 185..265)
        let right_sky_mae = region_mae(266, 320, 185, 265);
        // 4. Character head interior (x = 190..250, y = 195..265)
        let head_mae = region_mae(190, 250, 195, 265);
        assert!(
            cloud_mae < 5.0,
            "Bright clipped-white cloud right of pole must not suffer bogus (0, 0) snap squiggles (cloud_mae={cloud_mae:.2})"
        );
        assert!(
            pole_mae < 12.0,
            "Thin wooden pole must stay intact across clipped clouds (pole_mae={pole_mae:.2})"
        );
        assert!(
            right_sky_mae < 8.0,
            "Disoccluded sky beside dark hair must not suffer dilated (0, 0) tumors (right_sky_mae={right_sky_mae:.2})"
        );
        assert!(
            head_mae < 5.0,
            "Stationary dark-haired character head must stay solid during spin (head_mae={head_mae:.2})"
        );

        renderer.destroy(&gl);
        painter.destroy();
    }
}
