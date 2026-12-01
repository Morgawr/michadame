pub mod loader;
pub mod springbone;

use crate::vtuber::rig::{ArkitBlendshape, EvaluatedAvatarPose, VrmPresetExpression};
use eframe::glow::{self, HasContext};
use glam::{Mat4, Quat, Vec3};
use loader::{
    compute_bust_camera_matrices, AlphaModeKind, BustCameraParams, DecodedRgbaTexture,
    ExpressionBinding, LoadedVrmAsset, MorphDeltaArrayCpu, MtoonMaterialDef, OutlineModeKind,
    VrmPrimitiveCpu, VrmVertex, MAX_JOINTS_PER_PRIMITIVE,
};
use springbone::SpringBoneWorld;

const VS_VRM_SKIN_SRC: &str = include_str!("shaders/vs_vrm_skin.glsl");
const FS_MTOON_SRC: &str = include_str!("shaders/fs_mtoon.glsl");
const MAX_ACTIVE_MORPHS_PER_DRAW: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelDims {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct AvatarDrawFrame {
    pub dt: f32,
    pub viewport: PixelDims,
    pub camera_zoom: f32,
    pub camera_offset_y: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct GlShaderSources {
    pub vertex: &'static str,
    pub fragment: &'static str,
}

#[derive(Clone, Copy)]
enum ShaderStage {
    Vertex,
    Fragment,
}

impl ShaderStage {
    fn gl_enum(self) -> u32 {
        match self {
            Self::Vertex => glow::VERTEX_SHADER,
            Self::Fragment => glow::FRAGMENT_SHADER,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Vertex => "Vertex",
            Self::Fragment => "Fragment",
        }
    }
}

const MOUTH_VOWEL_SLOTS: [VrmPresetExpression; 5] = [
    VrmPresetExpression::Aa,
    VrmPresetExpression::Ih,
    VrmPresetExpression::Ou,
    VrmPresetExpression::Ee,
    VrmPresetExpression::Oh,
];

const EYE_LOOK_SLOTS: [VrmPresetExpression; 4] = [
    VrmPresetExpression::LookUp,
    VrmPresetExpression::LookDown,
    VrmPresetExpression::LookLeft,
    VrmPresetExpression::LookRight,
];

struct EmotionSuppression {
    blink: bool,
    mouth: bool,
}

/// CPU-side skeletal, morph-target, and secondary physics (SpringBone) evaluator for a loaded VRM.
pub struct VrmAvatarCpuAnimator {
    pub asset: LoadedVrmAsset,
    pub spring_world: SpringBoneWorld,
    pub local_rotations: Vec<Quat>,
    pub local_translations: Vec<Vec3>,
    pub world_matrices: Vec<Mat4>,
    mesh_morph_weights: Vec<Vec<f32>>,
    pub primitive_active_morphs: Vec<Vec<(i32, f32)>>,
    rest_left_arm_dir: Vec3,
    rest_right_arm_dir: Vec3,
}

impl VrmAvatarCpuAnimator {
    pub fn new(asset: LoadedVrmAsset) -> Self {
        let local_rotations = asset.nodes.iter().map(|n| n.rest_rotation).collect();
        let local_translations = asset.nodes.iter().map(|n| n.rest_translation).collect();
        let world_matrices = asset.nodes.iter().map(|n| n.rest_world_matrix).collect();
        let mesh_morph_weights = init_mesh_morph_weights(&asset);
        let primitive_active_morphs = vec![Vec::new(); asset.primitives.len()];

        let rest_left_arm_dir = compute_rest_arm_world_dir(
            &asset,
            asset.humanoid.left_upper_arm,
            asset.humanoid.left_lower_arm,
            Vec3::X,
        );
        let rest_right_arm_dir = compute_rest_arm_world_dir(
            &asset,
            asset.humanoid.right_upper_arm,
            asset.humanoid.right_lower_arm,
            Vec3::NEG_X,
        );
        let spring_world =
            SpringBoneWorld::new(asset.spring_colliders.clone(), asset.spring_links.clone());

        Self {
            asset,
            spring_world,
            local_rotations,
            local_translations,
            world_matrices,
            mesh_morph_weights,
            primitive_active_morphs,
            rest_left_arm_dir,
            rest_right_arm_dir,
        }
    }

    /// Evaluates humanoid bone transforms, world matrices, SpringBone hair/cloth physics,
    /// and per-primitive morph target weights for the current display frame.
    pub fn animate(&mut self, dt: f32, pose: &EvaluatedAvatarPose) {
        self.reset_local_pose();
        self.apply_hips_offset(pose.hips_offset);
        self.apply_upper_body_rotations(pose);
        self.apply_arm_relaxation(pose);
        self.update_world_matrices();
        self.spring_world.step(
            dt,
            self.asset.root_transform,
            &mut self.local_rotations,
            &mut self.world_matrices,
        );
        self.evaluate_expressions(pose);
    }

    fn reset_local_pose(&mut self) {
        for (i, node) in self.asset.nodes.iter().enumerate() {
            self.local_rotations[i] = node.rest_rotation;
            self.local_translations[i] = node.rest_translation;
        }
    }

    fn apply_hips_offset(&mut self, hips_offset: Vec3) {
        let Some(hips_idx) = self.asset.humanoid.hips else {
            return;
        };
        let Some(hips_node) = self.asset.nodes.get(hips_idx) else {
            return;
        };
        let parent_world = hips_node
            .parent
            .and_then(|p| self.asset.nodes.get(p))
            .map(|p| p.rest_world_matrix)
            .unwrap_or(self.asset.root_transform);
        let local_offset = parent_world.inverse().transform_vector3(hips_offset);
        if local_offset.is_finite() {
            self.local_translations[hips_idx] = hips_node.rest_translation + local_offset;
        }
    }

    fn apply_upper_body_rotations(&mut self, pose: &EvaluatedAvatarPose) {
        let h = self.asset.humanoid;
        self.apply_char_bone_rot(h.spine, pose.spine_rot);
        self.apply_char_bone_rot(h.chest, pose.chest_rot);
        self.apply_char_bone_rot(h.upper_chest, pose.upper_chest_rot);
        self.apply_char_bone_rot(h.neck, pose.neck_rot);
        self.apply_char_bone_rot(h.head, pose.head_rot);
        self.apply_char_bone_rot(h.left_eye, pose.left_eye_rot);
        self.apply_char_bone_rot(h.right_eye, pose.right_eye_rot);
        self.apply_char_bone_rot(h.left_shoulder, pose.left_shoulder_rot);
        self.apply_char_bone_rot(h.right_shoulder, pose.right_shoulder_rot);
    }

    fn apply_arm_relaxation(&mut self, pose: &EvaluatedAvatarPose) {
        let h = self.asset.humanoid;
        let relax = pose.arm_relax_angle.clamp(0.0, 1.35);
        let desired_y = -relax.sin();
        if self.rest_left_arm_dir.y > desired_y + 0.05 {
            let target_l = Vec3::new(relax.cos(), desired_y, 0.04).normalize();
            let r_char_l = Quat::from_rotation_arc(self.rest_left_arm_dir, target_l);
            self.apply_char_bone_rot(h.left_upper_arm, r_char_l);
        }
        if self.rest_right_arm_dir.y > desired_y + 0.05 {
            let target_r = Vec3::new(-relax.cos(), desired_y, 0.04).normalize();
            let r_char_r = Quat::from_rotation_arc(self.rest_right_arm_dir, target_r);
            self.apply_char_bone_rot(h.right_upper_arm, r_char_r);
        }

        let elbow = pose.elbow_bend_angle.clamp(0.0, 0.6);
        if elbow > 1e-4 {
            let bend_l = Quat::from_euler(glam::EulerRot::XYZ, -0.04, -elbow, 0.05);
            let bend_r = Quat::from_euler(glam::EulerRot::XYZ, -0.04, elbow, -0.05);
            self.apply_char_bone_rot(h.left_lower_arm, bend_l);
            self.apply_char_bone_rot(h.right_lower_arm, bend_r);
        }
    }

    fn update_world_matrices(&mut self) {
        for &idx in &self.asset.topological_order {
            let node = &self.asset.nodes[idx];
            let local = Mat4::from_scale_rotation_translation(
                node.rest_scale,
                self.local_rotations[idx],
                self.local_translations[idx],
            );
            let parent_m = node
                .parent
                .map(|p| self.world_matrices[p])
                .unwrap_or(self.asset.root_transform);
            self.world_matrices[idx] = parent_m * local;
        }
    }

    fn apply_char_bone_rot(&mut self, bone_opt: Option<usize>, r_char: Quat) {
        let Some(idx) = bone_opt else {
            return;
        };
        let Some(node) = self.asset.nodes.get(idx) else {
            return;
        };
        let w0 = node.rest_world_rotation;
        let local_delta = w0.inverse() * r_char * w0;
        self.local_rotations[idx] = (node.rest_rotation * local_delta).normalize();
    }

    fn evaluate_expressions(&mut self, pose: &EvaluatedAvatarPose) {
        for weights in &mut self.mesh_morph_weights {
            weights.fill(0.0);
        }
        let arkit_binds = &self.asset.arkit_expressions;
        let has_arkit_blink = !arkit_binds[ArkitBlendshape::EyeBlinkLeft as usize]
            .binds
            .is_empty()
            && !arkit_binds[ArkitBlendshape::EyeBlinkRight as usize]
                .binds
                .is_empty();
        let has_arkit_mouth = !arkit_binds[ArkitBlendshape::JawOpen as usize]
            .binds
            .is_empty();

        self.apply_arkit_expressions(pose);
        let suppressed = self.apply_emotion_presets(pose);

        if !has_arkit_blink && !suppressed.blink {
            self.apply_fallback_blinks(pose);
        }
        if !has_arkit_mouth && !suppressed.mouth {
            self.apply_preset_slots(pose, &MOUTH_VOWEL_SLOTS);
        }
        if self.asset.humanoid.left_eye.is_none() && self.asset.humanoid.right_eye.is_none() {
            self.apply_preset_slots(pose, &EYE_LOOK_SLOTS);
        }
        self.clamp_and_rebuild_active_morphs();
    }

    fn apply_arkit_expressions(&mut self, pose: &EvaluatedAvatarPose) {
        if !self.asset.has_any_arkit_binds {
            return;
        }
        for (binding, &w) in self.asset.arkit_expressions.iter().zip(&pose.arkit) {
            if w > 0.002 {
                apply_expression_binding(binding, w, &mut self.mesh_morph_weights);
            }
        }
    }

    fn apply_emotion_presets(&mut self, pose: &EvaluatedAvatarPose) -> EmotionSuppression {
        let mut suppressed = EmotionSuppression {
            blink: false,
            mouth: false,
        };
        let emotion_slots = [
            VrmPresetExpression::Happy,
            VrmPresetExpression::Angry,
            VrmPresetExpression::Sad,
            VrmPresetExpression::Relaxed,
            VrmPresetExpression::Surprised,
            VrmPresetExpression::Neutral,
        ];
        for slot in emotion_slots {
            let idx = slot as usize;
            let w = pose.vrm_presets[idx];
            let bind = &self.asset.preset_expressions[idx];
            let skip_for_arkit = self.asset.has_any_arkit_binds
                && matches!(
                    slot,
                    VrmPresetExpression::Relaxed | VrmPresetExpression::Surprised
                );
            if w <= 0.01 || bind.binds.is_empty() || skip_for_arkit {
                continue;
            }
            apply_expression_binding(bind, w, &mut self.mesh_morph_weights);
            if w > 0.25 {
                suppressed.blink |= bind.override_blink;
                suppressed.mouth |= bind.override_mouth;
            }
        }
        suppressed
    }

    fn apply_fallback_blinks(&mut self, pose: &EvaluatedAvatarPose) {
        let presets = &self.asset.preset_expressions;
        let bl_bind = &presets[VrmPresetExpression::BlinkLeft as usize];
        let br_bind = &presets[VrmPresetExpression::BlinkRight as usize];
        let unified_bind = &presets[VrmPresetExpression::Blink as usize];

        let wl = pose.vrm_presets[VrmPresetExpression::BlinkLeft as usize];
        let wr = pose.vrm_presets[VrmPresetExpression::BlinkRight as usize];
        if !bl_bind.binds.is_empty() && !br_bind.binds.is_empty() {
            if wl > 0.002 {
                apply_expression_binding(bl_bind, wl, &mut self.mesh_morph_weights);
            }
            if wr > 0.002 {
                apply_expression_binding(br_bind, wr, &mut self.mesh_morph_weights);
            }
        } else if !unified_bind.binds.is_empty() && 0.5 * (wl + wr) > 0.002 {
            apply_expression_binding(unified_bind, 0.5 * (wl + wr), &mut self.mesh_morph_weights);
        }
    }

    fn apply_preset_slots(&mut self, pose: &EvaluatedAvatarPose, slots: &[VrmPresetExpression]) {
        for &slot in slots {
            let idx = slot as usize;
            let w = pose.vrm_presets[idx];
            if w > 0.002 {
                apply_expression_binding(
                    &self.asset.preset_expressions[idx],
                    w,
                    &mut self.mesh_morph_weights,
                );
            }
        }
    }

    fn clamp_and_rebuild_active_morphs(&mut self) {
        for weights in &mut self.mesh_morph_weights {
            for w in weights.iter_mut() {
                *w = w.clamp(0.0, 1.0);
            }
        }
        for (prim_idx, prim) in self.asset.primitives.iter().enumerate() {
            let active = &mut self.primitive_active_morphs[prim_idx];
            active.clear();
            let Some(mesh_weights) = self.mesh_morph_weights.get(prim.mesh_idx) else {
                continue;
            };
            collect_active_morphs(mesh_weights, prim.morph_target_count, active);
        }
    }
}

fn init_mesh_morph_weights(asset: &LoadedVrmAsset) -> Vec<Vec<f32>> {
    let max_mesh_idx = asset
        .primitives
        .iter()
        .map(|p| p.mesh_idx)
        .max()
        .unwrap_or(0);
    let mut mesh_target_counts = vec![0usize; max_mesh_idx + 1];
    for prim in &asset.primitives {
        mesh_target_counts[prim.mesh_idx] =
            mesh_target_counts[prim.mesh_idx].max(prim.morph_target_count);
    }
    mesh_target_counts
        .into_iter()
        .map(|cnt| vec![0.0f32; cnt])
        .collect()
}

fn collect_active_morphs(
    mesh_weights: &[f32],
    morph_target_count: usize,
    active: &mut Vec<(i32, f32)>,
) {
    if morph_target_count == 0 {
        return;
    }
    active.extend(
        mesh_weights
            .iter()
            .take(morph_target_count)
            .enumerate()
            .filter(|(_, &w)| w > 0.002)
            .map(|(idx, &w)| (idx as i32, w)),
    );
    if active.len() > MAX_ACTIVE_MORPHS_PER_DRAW {
        active.sort_by(|a, b| b.1.total_cmp(&a.1));
        active.truncate(MAX_ACTIVE_MORPHS_PER_DRAW);
    }
}

fn compute_rest_arm_world_dir(
    asset: &LoadedVrmAsset,
    upper_opt: Option<usize>,
    lower_opt: Option<usize>,
    fallback: Vec3,
) -> Vec3 {
    let (Some(u), Some(l)) = (upper_opt, lower_opt) else {
        return fallback;
    };
    let (Some(un), Some(ln)) = (asset.nodes.get(u), asset.nodes.get(l)) else {
        return fallback;
    };
    let p_u = un.rest_world_matrix.transform_point3(Vec3::ZERO);
    let p_l = ln.rest_world_matrix.transform_point3(Vec3::ZERO);
    let d = p_l - p_u;
    if d.length_squared() > 1e-5 {
        d.normalize()
    } else {
        fallback
    }
}

fn apply_expression_binding(
    binding: &ExpressionBinding,
    input_weight: f32,
    mesh_morph_weights: &mut [Vec<f32>],
) {
    if binding.binds.is_empty() {
        return;
    }
    let effective = if binding.is_binary {
        if input_weight >= 0.5 {
            1.0
        } else {
            0.0
        }
    } else {
        input_weight.clamp(0.0, 1.0)
    };
    if effective <= 0.001 {
        return;
    }
    for b in &binding.binds {
        if let Some(mesh_vec) = mesh_morph_weights.get_mut(b.mesh_idx) {
            if let Some(slot) = mesh_vec.get_mut(b.target_idx) {
                *slot += effective * b.weight;
            }
        }
    }
}

struct GpuVrmPrimitive {
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    ibo: glow::Buffer,
    index_count: i32,
    morph_tex_array: Option<glow::Texture>,
    morph_tex_width: i32,
}

struct MtoonVertexUniforms {
    u_view_proj: Option<glow::UniformLocation>,
    u_view_mat: Option<glow::UniformLocation>,
    u_node_world: Option<glow::UniformLocation>,
    u_has_skin: Option<glow::UniformLocation>,
    u_joint_matrices: Option<glow::UniformLocation>,
    u_has_morphs: Option<glow::UniformLocation>,
    u_morph_deltas: Option<glow::UniformLocation>,
    u_morph_tex_width: Option<glow::UniformLocation>,
    u_active_morph_count: Option<glow::UniformLocation>,
    u_active_morph_indices: Option<glow::UniformLocation>,
    u_active_morph_weights: Option<glow::UniformLocation>,
    u_outline_mode: Option<glow::UniformLocation>,
    u_outline_width: Option<glow::UniformLocation>,
    u_viewport_size: Option<glow::UniformLocation>,
}

struct MtoonMaterialUniforms {
    u_main_tex: Option<glow::UniformLocation>,
    u_shade_tex: Option<glow::UniformLocation>,
    u_matcap_tex: Option<glow::UniformLocation>,
    u_base_color: Option<glow::UniformLocation>,
    u_shade_color: Option<glow::UniformLocation>,
    u_uv_transform: Option<glow::UniformLocation>,
    u_shading_shift: Option<glow::UniformLocation>,
    u_shading_toony: Option<glow::UniformLocation>,
    u_rim_color: Option<glow::UniformLocation>,
    u_rim_fresnel_power: Option<glow::UniformLocation>,
    u_rim_lift: Option<glow::UniformLocation>,
    u_matcap_factor: Option<glow::UniformLocation>,
    u_has_matcap: Option<glow::UniformLocation>,
    u_alpha_mode: Option<glow::UniformLocation>,
    u_alpha_cutoff: Option<glow::UniformLocation>,
    u_is_outline_pass: Option<glow::UniformLocation>,
    u_outline_color: Option<glow::UniformLocation>,
    u_outline_lighting_mix: Option<glow::UniformLocation>,
    u_light_dir: Option<glow::UniformLocation>,
    u_camera_pos: Option<glow::UniformLocation>,
}

struct MtoonShaderProgram {
    program: glow::Program,
    vert: MtoonVertexUniforms,
    mat: MtoonMaterialUniforms,
}

impl MtoonShaderProgram {
    unsafe fn compile(gl: &glow::Context) -> Result<Self, String> {
        let program = compile_gl_program(
            gl,
            GlShaderSources {
                vertex: VS_VRM_SKIN_SRC,
                fragment: FS_MTOON_SRC,
            },
        )?;
        Ok(Self {
            program,
            vert: MtoonVertexUniforms::resolve(gl, program),
            mat: MtoonMaterialUniforms::resolve(gl, program),
        })
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_program(self.program);
    }
}

impl MtoonVertexUniforms {
    unsafe fn resolve(gl: &glow::Context, program: glow::Program) -> Self {
        let loc = |name: &str| gl.get_uniform_location(program, name);
        let arr_loc =
            |base: &str, zero: &str| gl.get_uniform_location(program, zero).or_else(|| loc(base));
        Self {
            u_view_proj: loc("u_view_proj"),
            u_view_mat: loc("u_view_mat"),
            u_node_world: loc("u_node_world"),
            u_has_skin: loc("u_has_skin"),
            u_joint_matrices: arr_loc("u_joint_matrices", "u_joint_matrices[0]"),
            u_has_morphs: loc("u_has_morphs"),
            u_morph_deltas: loc("u_morph_deltas"),
            u_morph_tex_width: loc("u_morph_tex_width"),
            u_active_morph_count: loc("u_active_morph_count"),
            u_active_morph_indices: arr_loc("u_active_morph_indices", "u_active_morph_indices[0]"),
            u_active_morph_weights: arr_loc("u_active_morph_weights", "u_active_morph_weights[0]"),
            u_outline_mode: loc("u_outline_mode"),
            u_outline_width: loc("u_outline_width"),
            u_viewport_size: loc("u_viewport_size"),
        }
    }
}

impl MtoonMaterialUniforms {
    unsafe fn resolve(gl: &glow::Context, program: glow::Program) -> Self {
        let loc = |name: &str| gl.get_uniform_location(program, name);
        Self {
            u_main_tex: loc("u_main_tex"),
            u_shade_tex: loc("u_shade_tex"),
            u_matcap_tex: loc("u_matcap_tex"),
            u_base_color: loc("u_base_color"),
            u_shade_color: loc("u_shade_color"),
            u_uv_transform: loc("u_uv_transform"),
            u_shading_shift: loc("u_shading_shift"),
            u_shading_toony: loc("u_shading_toony"),
            u_rim_color: loc("u_rim_color"),
            u_rim_fresnel_power: loc("u_rim_fresnel_power"),
            u_rim_lift: loc("u_rim_lift"),
            u_matcap_factor: loc("u_matcap_factor"),
            u_has_matcap: loc("u_has_matcap"),
            u_alpha_mode: loc("u_alpha_mode"),
            u_alpha_cutoff: loc("u_alpha_cutoff"),
            u_is_outline_pass: loc("u_is_outline_pass"),
            u_outline_color: loc("u_outline_color"),
            u_outline_lighting_mix: loc("u_outline_lighting_mix"),
            u_light_dir: loc("u_light_dir"),
            u_camera_pos: loc("u_camera_pos"),
        }
    }
}

/// GPU-uploaded VRM avatar (VAOs, VBOs, IBOs, MToon textures, `RGBA32F` morph texture arrays)
/// paired with its `VrmAvatarCpuAnimator`.
pub struct GpuVrmAvatar {
    pub animator: VrmAvatarCpuAnimator,
    shader: MtoonShaderProgram,
    textures: Vec<glow::Texture>,
    white_tex: glow::Texture,
    black_tex: glow::Texture,
    dummy_morph_array: glow::Texture,
    primitives: Vec<GpuVrmPrimitive>,
    joint_palette_scratch: Vec<f32>,
    morph_indices_scratch: [i32; MAX_ACTIVE_MORPHS_PER_DRAW],
    morph_weights_scratch: [f32; MAX_ACTIVE_MORPHS_PER_DRAW],
}

impl GpuVrmAvatar {
    pub unsafe fn upload(gl: &glow::Context, mut asset: LoadedVrmAsset) -> Result<Self, String> {
        let shader = MtoonShaderProgram::compile(gl)?;
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);

        let (white_tex, black_tex, dummy_morph_array) = create_fallback_gpu_textures(gl)?;
        let textures = std::mem::take(&mut asset.textures)
            .into_iter()
            .map(|tex| upload_decoded_texture(gl, &tex))
            .collect::<Result<Vec<_>, _>>()?;
        let primitives = asset
            .primitives
            .iter_mut()
            .map(|prim| upload_vrm_primitive(gl, prim))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            animator: VrmAvatarCpuAnimator::new(asset),
            shader,
            textures,
            white_tex,
            black_tex,
            dummy_morph_array,
            primitives,
            joint_palette_scratch: Vec::with_capacity(MAX_JOINTS_PER_PRIMITIVE * 16),
            morph_indices_scratch: [0; MAX_ACTIVE_MORPHS_PER_DRAW],
            morph_weights_scratch: [0.0; MAX_ACTIVE_MORPHS_PER_DRAW],
        })
    }

    pub unsafe fn animate_and_draw(
        &mut self,
        gl: &glow::Context,
        pose: &EvaluatedAvatarPose,
        frame: AvatarDrawFrame,
    ) {
        self.animator.animate(frame.dt, pose);
        self.upload_frame_uniforms(gl, frame);

        gl.enable(glow::DEPTH_TEST);
        gl.depth_func(glow::LEQUAL);
        gl.front_face(glow::CCW);

        let draw_count = self.animator.asset.draw_order.len();
        for order_i in 0..draw_count {
            let prim_idx = self.animator.asset.draw_order[order_i];
            self.draw_primitive(gl, prim_idx);
        }
        gl.bind_vertex_array(None);
    }

    unsafe fn upload_frame_uniforms(&self, gl: &glow::Context, frame: AvatarDrawFrame) {
        let aspect = frame.viewport.width.max(1) as f32 / frame.viewport.height.max(1) as f32;
        let (view, proj, cam_pos) = compute_bust_camera_matrices(
            &self.animator.asset.framing,
            BustCameraParams {
                aspect,
                zoom: frame.camera_zoom,
                offset_y: frame.camera_offset_y,
            },
        );
        let view_proj = proj * view;
        let light_dir = Vec3::new(0.28, 0.44, 0.85).normalize();

        let s = &self.shader;
        gl.use_program(Some(s.program));
        gl.uniform_matrix_4_f32_slice(
            s.vert.u_view_proj.as_ref(),
            false,
            &view_proj.to_cols_array(),
        );
        gl.uniform_matrix_4_f32_slice(s.vert.u_view_mat.as_ref(), false, &view.to_cols_array());
        gl.uniform_2_f32(
            s.vert.u_viewport_size.as_ref(),
            frame.viewport.width as f32,
            frame.viewport.height as f32,
        );
        gl.uniform_3_f32(
            s.mat.u_light_dir.as_ref(),
            light_dir.x,
            light_dir.y,
            light_dir.z,
        );
        gl.uniform_3_f32(s.mat.u_camera_pos.as_ref(), cam_pos.x, cam_pos.y, cam_pos.z);
        gl.uniform_1_i32(s.mat.u_main_tex.as_ref(), 0);
        gl.uniform_1_i32(s.mat.u_shade_tex.as_ref(), 1);
        gl.uniform_1_i32(s.mat.u_matcap_tex.as_ref(), 2);
        gl.uniform_1_i32(s.vert.u_morph_deltas.as_ref(), 3);
    }

    unsafe fn draw_primitive(&mut self, gl: &glow::Context, prim_idx: usize) {
        let index_count = self.primitives[prim_idx].index_count;
        if index_count <= 0 {
            return;
        }
        gl.bind_vertex_array(Some(self.primitives[prim_idx].vao));
        self.upload_primitive_skin(gl, prim_idx);
        self.bind_primitive_morphs(gl, prim_idx);

        let mat_idx = self.animator.asset.primitives[prim_idx].material_idx;
        let mat = &self.animator.asset.materials[mat_idx];
        self.bind_material_textures_and_uniforms(gl, mat);
        configure_material_render_state(gl, mat);

        let s = &self.shader;
        gl.uniform_1_i32(s.vert.u_outline_mode.as_ref(), 0);
        gl.uniform_1_f32(s.vert.u_outline_width.as_ref(), 0.0);
        gl.uniform_1_i32(s.mat.u_is_outline_pass.as_ref(), 0);
        gl.draw_elements(glow::TRIANGLES, index_count, glow::UNSIGNED_INT, 0);

        self.draw_outline_if_enabled(gl, mat, index_count);
    }

    unsafe fn upload_primitive_skin(&mut self, gl: &glow::Context, prim_idx: usize) {
        let cpu_prim = &self.animator.asset.primitives[prim_idx];
        let s = &self.shader.vert;
        let node_world = self
            .animator
            .world_matrices
            .get(cpu_prim.node_idx)
            .copied()
            .unwrap_or(Mat4::IDENTITY);
        gl.uniform_matrix_4_f32_slice(s.u_node_world.as_ref(), false, &node_world.to_cols_array());

        if cpu_prim.joint_nodes.is_empty() {
            gl.uniform_1_i32(s.u_has_skin.as_ref(), 0);
            return;
        }
        gl.uniform_1_i32(s.u_has_skin.as_ref(), 1);
        self.joint_palette_scratch.clear();
        for &(j_node, ibm) in &cpu_prim.joint_nodes {
            let jm = self
                .animator
                .world_matrices
                .get(j_node)
                .copied()
                .unwrap_or(Mat4::IDENTITY)
                * ibm;
            self.joint_palette_scratch
                .extend_from_slice(&jm.to_cols_array());
        }
        gl.uniform_matrix_4_f32_slice(
            s.u_joint_matrices.as_ref(),
            false,
            &self.joint_palette_scratch,
        );
    }

    unsafe fn bind_primitive_morphs(&mut self, gl: &glow::Context, prim_idx: usize) {
        let s = &self.shader.vert;
        let gpu_prim = &self.primitives[prim_idx];
        gl.active_texture(glow::TEXTURE3);
        let Some(morph_tex) = gpu_prim.morph_tex_array else {
            gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(self.dummy_morph_array));
            gl.uniform_1_i32(s.u_has_morphs.as_ref(), 0);
            gl.uniform_1_i32(s.u_active_morph_count.as_ref(), 0);
            return;
        };

        gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(morph_tex));
        let active = &self.animator.primitive_active_morphs[prim_idx];
        if active.is_empty() {
            gl.uniform_1_i32(s.u_has_morphs.as_ref(), 0);
            gl.uniform_1_i32(s.u_active_morph_count.as_ref(), 0);
            return;
        }

        let count = active.len().min(MAX_ACTIVE_MORPHS_PER_DRAW);
        for (k, &(idx, w)) in active.iter().take(count).enumerate() {
            self.morph_indices_scratch[k] = idx;
            self.morph_weights_scratch[k] = w;
        }
        gl.uniform_1_i32(s.u_has_morphs.as_ref(), 1);
        gl.uniform_1_i32(s.u_morph_tex_width.as_ref(), gpu_prim.morph_tex_width);
        gl.uniform_1_i32(s.u_active_morph_count.as_ref(), count as i32);
        gl.uniform_1_i32_slice(
            s.u_active_morph_indices.as_ref(),
            &self.morph_indices_scratch[..count],
        );
        gl.uniform_1_f32_slice(
            s.u_active_morph_weights.as_ref(),
            &self.morph_weights_scratch[..count],
        );
    }

    unsafe fn bind_material_textures_and_uniforms(
        &self,
        gl: &glow::Context,
        mat: &MtoonMaterialDef,
    ) {
        self.bind_material_textures(gl, mat);
        upload_material_uniforms(gl, &self.shader.mat, mat);
    }

    unsafe fn bind_material_textures(&self, gl: &glow::Context, mat: &MtoonMaterialDef) {
        let main_gl_tex = mat
            .main_tex
            .and_then(|i| self.textures.get(i).copied())
            .unwrap_or(self.white_tex);
        let shade_gl_tex = mat
            .shade_tex
            .or(mat.main_tex)
            .and_then(|i| self.textures.get(i).copied())
            .unwrap_or(main_gl_tex);
        let matcap_gl_tex = mat
            .matcap_tex
            .and_then(|i| self.textures.get(i).copied())
            .unwrap_or(self.black_tex);

        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(main_gl_tex));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(shade_gl_tex));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, Some(matcap_gl_tex));
    }

    unsafe fn draw_outline_if_enabled(
        &self,
        gl: &glow::Context,
        mat: &MtoonMaterialDef,
        index_count: i32,
    ) {
        if mat.outline_mode == OutlineModeKind::None
            || mat.outline_width <= 1e-5
            || mat.outline_color[3] <= 0.01
        {
            return;
        }
        let s = &self.shader;
        gl.enable(glow::CULL_FACE);
        gl.cull_face(glow::FRONT);
        gl.uniform_1_i32(s.vert.u_outline_mode.as_ref(), mat.outline_mode as i32);
        gl.uniform_1_f32(s.vert.u_outline_width.as_ref(), mat.outline_width);
        gl.uniform_1_i32(s.mat.u_is_outline_pass.as_ref(), 1);
        gl.uniform_4_f32_slice(s.mat.u_outline_color.as_ref(), &mat.outline_color);
        gl.uniform_1_f32(
            s.mat.u_outline_lighting_mix.as_ref(),
            mat.outline_lighting_mix,
        );
        gl.draw_elements(glow::TRIANGLES, index_count, glow::UNSIGNED_INT, 0);
    }

    pub unsafe fn destroy(&mut self, gl: &glow::Context) {
        for p in self.primitives.drain(..) {
            gl.delete_vertex_array(p.vao);
            gl.delete_buffer(p.vbo);
            gl.delete_buffer(p.ibo);
            if let Some(tex) = p.morph_tex_array {
                gl.delete_texture(tex);
            }
        }
        for tex in self.textures.drain(..) {
            gl.delete_texture(tex);
        }
        gl.delete_texture(self.white_tex);
        gl.delete_texture(self.black_tex);
        gl.delete_texture(self.dummy_morph_array);
        self.shader.destroy(gl);
    }
}

unsafe fn upload_material_uniforms(
    gl: &glow::Context,
    m: &MtoonMaterialUniforms,
    mat: &MtoonMaterialDef,
) {
    gl.uniform_4_f32_slice(m.u_base_color.as_ref(), &mat.base_color);
    gl.uniform_3_f32_slice(m.u_shade_color.as_ref(), &mat.shade_color);
    gl.uniform_4_f32_slice(m.u_uv_transform.as_ref(), &mat.uv_transform);
    gl.uniform_1_f32(m.u_shading_shift.as_ref(), mat.shading_shift);
    gl.uniform_1_f32(m.u_shading_toony.as_ref(), mat.shading_toony);
    gl.uniform_3_f32_slice(m.u_rim_color.as_ref(), &mat.rim_color);
    gl.uniform_1_f32(m.u_rim_fresnel_power.as_ref(), mat.rim_fresnel_power);
    gl.uniform_1_f32(m.u_rim_lift.as_ref(), mat.rim_lift);
    gl.uniform_3_f32_slice(m.u_matcap_factor.as_ref(), &mat.matcap_factor);
    gl.uniform_1_i32(m.u_has_matcap.as_ref(), i32::from(mat.matcap_tex.is_some()));
    gl.uniform_1_i32(m.u_alpha_mode.as_ref(), mat.alpha_mode as i32);
    gl.uniform_1_f32(m.u_alpha_cutoff.as_ref(), mat.alpha_cutoff);
}

unsafe fn create_fallback_gpu_textures(
    gl: &glow::Context,
) -> Result<(glow::Texture, glow::Texture, glow::Texture), String> {
    let white = DecodedRgbaTexture {
        width: 1,
        height: 1,
        rgba: vec![255, 255, 255, 255],
    };
    let black = DecodedRgbaTexture {
        width: 1,
        height: 1,
        rgba: vec![0, 0, 0, 255],
    };
    let white_tex = upload_rgba_2d_texture(gl, &white, false)?;
    let black_tex = upload_rgba_2d_texture(gl, &black, false)?;
    let dummy_morph = upload_morph_array_texture(gl, &dummy_morph_cpu())?;
    Ok((white_tex, black_tex, dummy_morph))
}

fn dummy_morph_cpu() -> MorphDeltaArrayCpu {
    MorphDeltaArrayCpu {
        width: 2,
        height: 1,
        layers: 1,
        data: vec![0.0; 8],
    }
}

unsafe fn upload_primitive_buffers(
    gl: &glow::Context,
    prim: &VrmPrimitiveCpu,
) -> Result<(glow::VertexArray, glow::Buffer, glow::Buffer), String> {
    let vao = gl
        .create_vertex_array()
        .map_err(|e| format!("Failed to create VRM VAO: {e}"))?;
    let vbo = gl
        .create_buffer()
        .map_err(|e| format!("Failed to create VRM VBO: {e}"))?;
    let ibo = gl
        .create_buffer()
        .map_err(|e| format!("Failed to create VRM IBO: {e}"))?;

    gl.bind_vertex_array(Some(vao));
    gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
    gl.buffer_data_u8_slice(
        glow::ARRAY_BUFFER,
        bytemuck::cast_slice(&prim.vertices),
        glow::STATIC_DRAW,
    );
    gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ibo));
    gl.buffer_data_u8_slice(
        glow::ELEMENT_ARRAY_BUFFER,
        bytemuck::cast_slice(&prim.indices),
        glow::STATIC_DRAW,
    );
    configure_vrm_vertex_attribs(gl);
    gl.bind_vertex_array(None);
    Ok((vao, vbo, ibo))
}

unsafe fn upload_vrm_primitive(
    gl: &glow::Context,
    prim: &mut VrmPrimitiveCpu,
) -> Result<GpuVrmPrimitive, String> {
    let (vao, vbo, ibo) = upload_primitive_buffers(gl, prim)?;
    let index_count = prim.indices.len() as i32;
    prim.vertices = Vec::new();
    prim.indices = Vec::new();

    let (morph_tex_array, morph_tex_width) = match prim.morphs.take() {
        Some(morph_cpu) => (
            Some(upload_morph_array_texture(gl, &morph_cpu)?),
            morph_cpu.width as i32,
        ),
        None => (None, 0),
    };

    Ok(GpuVrmPrimitive {
        vao,
        vbo,
        ibo,
        index_count,
        morph_tex_array,
        morph_tex_width,
    })
}

unsafe fn configure_vrm_vertex_attribs(gl: &glow::Context) {
    let stride = std::mem::size_of::<VrmVertex>() as i32;
    gl.enable_vertex_attrib_array(0);
    gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, stride, 0);
    gl.enable_vertex_attrib_array(1);
    gl.vertex_attrib_pointer_f32(1, 3, glow::FLOAT, false, stride, 12);
    gl.enable_vertex_attrib_array(2);
    gl.vertex_attrib_pointer_f32(2, 2, glow::FLOAT, false, stride, 24);
    gl.enable_vertex_attrib_array(3);
    gl.vertex_attrib_pointer_i32(3, 4, glow::UNSIGNED_SHORT, stride, 32);
    gl.enable_vertex_attrib_array(4);
    gl.vertex_attrib_pointer_f32(4, 4, glow::FLOAT, false, stride, 40);
}

unsafe fn configure_material_render_state(gl: &glow::Context, mat: &MtoonMaterialDef) {
    if mat.alpha_mode == AlphaModeKind::Blend {
        gl.enable(glow::BLEND);
        gl.blend_func_separate(
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
            glow::ONE,
            glow::ONE_MINUS_SRC_ALPHA,
        );
        gl.depth_mask(mat.z_write);
    } else {
        gl.disable(glow::BLEND);
        gl.depth_mask(true);
    }
    if mat.double_sided {
        gl.disable(glow::CULL_FACE);
    } else {
        gl.enable(glow::CULL_FACE);
        gl.cull_face(glow::BACK);
    }
}

unsafe fn compile_shader_stage(
    gl: &glow::Context,
    stage: ShaderStage,
    src: &str,
) -> Result<glow::Shader, String> {
    let shader = gl
        .create_shader(stage.gl_enum())
        .map_err(|e| format!("Failed to create {} shader: {e}", stage.label()))?;
    gl.shader_source(shader, src);
    gl.compile_shader(shader);
    if !gl.get_shader_compile_status(shader) {
        let log = gl.get_shader_info_log(shader);
        gl.delete_shader(shader);
        return Err(format!("{} shader compile error: {log}", stage.label()));
    }
    Ok(shader)
}

pub(crate) unsafe fn compile_gl_program(
    gl: &glow::Context,
    sources: GlShaderSources,
) -> Result<glow::Program, String> {
    let vs = compile_shader_stage(gl, ShaderStage::Vertex, sources.vertex)?;
    let fs = match compile_shader_stage(gl, ShaderStage::Fragment, sources.fragment) {
        Ok(fs) => fs,
        Err(e) => {
            gl.delete_shader(vs);
            return Err(e);
        }
    };

    let prog = gl
        .create_program()
        .map_err(|e| format!("Failed to create shader program: {e}"))?;
    gl.attach_shader(prog, vs);
    gl.attach_shader(prog, fs);
    gl.link_program(prog);
    gl.detach_shader(prog, vs);
    gl.detach_shader(prog, fs);
    gl.delete_shader(vs);
    gl.delete_shader(fs);

    if !gl.get_program_link_status(prog) {
        let log = gl.get_program_info_log(prog);
        gl.delete_program(prog);
        return Err(format!("Shader program link error: {log}"));
    }
    Ok(prog)
}

pub(crate) unsafe fn upload_decoded_texture(
    gl: &glow::Context,
    tex: &DecodedRgbaTexture,
) -> Result<glow::Texture, String> {
    upload_rgba_2d_texture(gl, tex, true)
}

pub(crate) unsafe fn upload_rgba_2d_texture(
    gl: &glow::Context,
    tex: &DecodedRgbaTexture,
    mipmaps: bool,
) -> Result<glow::Texture, String> {
    let gl_tex = gl
        .create_texture()
        .map_err(|e| format!("Failed to create 2D texture: {e}"))?;
    gl.bind_texture(glow::TEXTURE_2D, Some(gl_tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RGBA8 as i32,
        tex.width as i32,
        tex.height as i32,
        0,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        Some(&tex.rgba),
    );
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::REPEAT as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::REPEAT as i32);
    let min_filter = if mipmaps && tex.width > 1 && tex.height > 1 {
        gl.generate_mipmap(glow::TEXTURE_2D);
        glow::LINEAR_MIPMAP_LINEAR as i32
    } else {
        glow::LINEAR as i32
    };
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, min_filter);
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MAG_FILTER,
        glow::LINEAR as i32,
    );
    gl.bind_texture(glow::TEXTURE_2D, None);
    Ok(gl_tex)
}

unsafe fn upload_morph_array_texture(
    gl: &glow::Context,
    morph: &MorphDeltaArrayCpu,
) -> Result<glow::Texture, String> {
    let tex = gl
        .create_texture()
        .map_err(|e| format!("Failed to create morph 2D array texture: {e}"))?;
    gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(tex));
    for (param, val) in [
        (glow::TEXTURE_MIN_FILTER, glow::NEAREST as i32),
        (glow::TEXTURE_MAG_FILTER, glow::NEAREST as i32),
        (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32),
        (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32),
    ] {
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, param, val);
    }
    gl.tex_image_3d(
        glow::TEXTURE_2D_ARRAY,
        0,
        glow::RGBA32F as i32,
        morph.width as i32,
        morph.height as i32,
        morph.layers as i32,
        0,
        glow::RGBA,
        glow::FLOAT,
        Some(bytemuck::cast_slice(&morph.data)),
    );
    gl.bind_texture(glow::TEXTURE_2D_ARRAY, None);
    Ok(tex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vtuber::vrm::loader::load_vrm_from_bytes;
    use crate::vtuber::vrm::loader::tests::build_minimal_test_vrm1_glb;

    #[test]
    fn test_cpu_animator_updates_head_world_matrix_and_aa_morph() {
        let glb = build_minimal_test_vrm1_glb();
        let asset = load_vrm_from_bytes(&glb).expect("load synthetic vrm");
        let mut animator = VrmAvatarCpuAnimator::new(asset);

        let mut pose = EvaluatedAvatarPose {
            head_rot: Quat::from_rotation_y(0.35),
            ..EvaluatedAvatarPose::default()
        };
        pose.vrm_presets[VrmPresetExpression::Aa as usize] = 0.80;

        animator.animate(1.0 / 60.0, &pose);

        assert_eq!(animator.primitive_active_morphs[0].len(), 1);
        assert_eq!(animator.primitive_active_morphs[0][0].0, 0);
        assert!((animator.primitive_active_morphs[0][0].1 - 0.80).abs() < 1e-4);

        let head_world = animator.world_matrices[1];
        let rest_head_world = animator.asset.nodes[1].rest_world_matrix;
        assert_ne!(head_world, rest_head_world);
    }
}
