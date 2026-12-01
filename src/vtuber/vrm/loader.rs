use super::springbone::{SpringColliderDef, SpringColliderShape, SpringJointLink};
use crate::vtuber::rig::{
    ArkitBlendshape, VrmPresetExpression, ARKIT_BLENDSHAPE_COUNT, VRM_PRESET_COUNT,
};
use anyhow::{anyhow, Context, Result};
use glam::{Mat4, Quat, Vec3, Vec4};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

pub const MAX_JOINTS_PER_PRIMITIVE: usize = 128;
pub const MORPH_TEX_WIDTH: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaModeKind {
    Opaque = 0,
    Mask = 1,
    Blend = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutlineModeKind {
    None = 0,
    World = 1,
    Screen = 2,
}

#[derive(Clone, Debug)]
pub struct MtoonMaterialDef {
    pub base_color: [f32; 4],
    pub main_tex: Option<usize>,
    pub uv_transform: [f32; 4], // offset_x, offset_y, scale_x, scale_y
    pub shade_color: [f32; 3],
    pub shade_tex: Option<usize>,
    pub shading_shift: f32,
    pub shading_toony: f32,
    pub matcap_tex: Option<usize>,
    pub matcap_factor: [f32; 3],
    pub rim_color: [f32; 3],
    pub rim_fresnel_power: f32,
    pub rim_lift: f32,
    pub alpha_mode: AlphaModeKind,
    pub alpha_cutoff: f32,
    pub z_write: bool,
    pub double_sided: bool,
    pub render_queue: i32,
    pub outline_mode: OutlineModeKind,
    pub outline_width: f32,
    pub outline_color: [f32; 4],
    pub outline_lighting_mix: f32,
}

impl Default for MtoonMaterialDef {
    fn default() -> Self {
        Self {
            base_color: [1.0, 1.0, 1.0, 1.0],
            main_tex: None,
            uv_transform: [0.0, 0.0, 1.0, 1.0],
            shade_color: [0.82, 0.78, 0.84],
            shade_tex: None,
            shading_shift: -0.05,
            shading_toony: 0.90,
            matcap_tex: None,
            matcap_factor: [0.0, 0.0, 0.0],
            rim_color: [0.0, 0.0, 0.0],
            rim_fresnel_power: 5.0,
            rim_lift: 0.0,
            alpha_mode: AlphaModeKind::Opaque,
            alpha_cutoff: 0.5,
            z_write: true,
            double_sided: false,
            render_queue: 2000,
            outline_mode: OutlineModeKind::None,
            outline_width: 0.0,
            outline_color: [0.12, 0.10, 0.14, 1.0],
            outline_lighting_mix: 0.5,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DecodedRgbaTexture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct VrmVertex {
    pub pos: [f32; 3],
    pub norm: [f32; 3],
    pub uv: [f32; 2],
    pub joints: [u16; 4],
    pub weights: [f32; 4],
}

#[derive(Clone, Debug)]
pub struct MorphDeltaArrayCpu {
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    /// Tightly packed `RGBA32F` (`width * height * layers * 4` floats).
    pub data: Vec<f32>,
}

#[derive(Clone, Debug)]
pub struct VrmPrimitiveCpu {
    pub mesh_idx: usize,
    pub node_idx: usize,
    pub material_idx: usize,
    pub vertices: Vec<VrmVertex>,
    pub indices: Vec<u32>,
    /// Remapped scene node indices + inverse bind matrices (`<= 128`) for this primitive.
    pub joint_nodes: Vec<(usize, Mat4)>,
    pub morphs: Option<MorphDeltaArrayCpu>,
    pub morph_target_count: usize,
}

#[derive(Clone, Debug)]
pub struct VrmNodeDef {
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub rest_translation: Vec3,
    pub rest_rotation: Quat,
    pub rest_scale: Vec3,
    pub rest_world_matrix: Mat4,
    pub rest_world_rotation: Quat,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct HumanoidBoneTable {
    pub hips: Option<usize>,
    pub spine: Option<usize>,
    pub chest: Option<usize>,
    pub upper_chest: Option<usize>,
    pub neck: Option<usize>,
    pub head: Option<usize>,
    pub left_eye: Option<usize>,
    pub right_eye: Option<usize>,
    pub left_shoulder: Option<usize>,
    pub right_shoulder: Option<usize>,
    pub left_upper_arm: Option<usize>,
    pub right_upper_arm: Option<usize>,
    pub left_lower_arm: Option<usize>,
    pub right_lower_arm: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
pub struct MorphBindDef {
    pub mesh_idx: usize,
    pub target_idx: usize,
    pub weight: f32,
}

#[derive(Clone, Debug, Default)]
pub struct ExpressionBinding {
    pub binds: Vec<MorphBindDef>,
    pub is_binary: bool,
    pub override_blink: bool,
    pub override_mouth: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct AvatarFramingMetrics {
    pub head_center: Vec3,
    pub crown_y: f32,
    pub bust_bottom_y: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct BustCameraParams {
    pub aspect: f32,
    pub zoom: f32,
    pub offset_y: f32,
}

pub struct LoadedVrmAsset {
    pub title: String,
    pub is_vrm0: bool,
    pub root_transform: Mat4,
    pub nodes: Vec<VrmNodeDef>,
    /// Topological order (`parent` always appears before `child`).
    pub topological_order: Vec<usize>,
    pub humanoid: HumanoidBoneTable,
    pub preset_expressions: [ExpressionBinding; VRM_PRESET_COUNT],
    pub arkit_expressions: [ExpressionBinding; ARKIT_BLENDSHAPE_COUNT],
    pub has_any_arkit_binds: bool,
    pub textures: Vec<DecodedRgbaTexture>,
    pub materials: Vec<MtoonMaterialDef>,
    pub primitives: Vec<VrmPrimitiveCpu>,
    pub draw_order: Vec<usize>,
    pub spring_colliders: Vec<SpringColliderDef>,
    pub spring_links: Vec<SpringJointLink>,
    pub framing: AvatarFramingMetrics,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Vec3OrXyz {
    Arr([f32; 3]),
    Obj {
        #[serde(default)]
        x: f32,
        #[serde(default)]
        y: f32,
        #[serde(default)]
        z: f32,
    },
}

impl Vec3OrXyz {
    fn to_vec3(&self) -> Vec3 {
        match *self {
            Self::Arr(a) => Vec3::from_array(a),
            Self::Obj { x, y, z } => Vec3::new(x, y, z),
        }
    }
}

impl Default for Vec3OrXyz {
    fn default() -> Self {
        Self::Arr([0.0, -1.0, 0.0])
    }
}

pub fn load_vrm_from_path(path: &Path) -> Result<LoadedVrmAsset> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Failed to read VRM file {}", path.display()))?;
    load_vrm_from_bytes(&bytes)
}

struct SceneHierarchy {
    nodes: Vec<VrmNodeDef>,
    topological_order: Vec<usize>,
    node_to_mesh: Vec<Option<usize>>,
}

struct VrmExtensionData {
    title: String,
    humanoid: HumanoidBoneTable,
    preset_expressions: [ExpressionBinding; VRM_PRESET_COUNT],
    arkit_expressions: [ExpressionBinding; ARKIT_BLENDSHAPE_COUNT],
    materials: Vec<MtoonMaterialDef>,
    spring_colliders: Vec<SpringColliderDef>,
    spring_links: Vec<SpringJointLink>,
}

impl VrmExtensionData {
    fn new(materials: Vec<MtoonMaterialDef>) -> Self {
        Self {
            title: "VRM Avatar".to_string(),
            humanoid: HumanoidBoneTable::default(),
            preset_expressions: std::array::from_fn(|_| ExpressionBinding::default()),
            arkit_expressions: std::array::from_fn(|_| ExpressionBinding::default()),
            materials,
            spring_colliders: Vec::new(),
            spring_links: Vec::new(),
        }
    }
}

fn detect_vrm_header(document: &gltf::Document) -> AssetMetadataHeader {
    let is_vrm1 = document.extension_value("VRMC_vrm").is_some();
    let is_vrm0 = !is_vrm1 && document.extension_value("VRM").is_some();
    let root_transform = if is_vrm0 {
        Mat4::from_rotation_y(std::f32::consts::PI)
    } else {
        Mat4::IDENTITY
    };
    AssetMetadataHeader {
        is_vrm0,
        root_transform,
    }
}

pub fn load_vrm_from_bytes(bytes: &[u8]) -> Result<LoadedVrmAsset> {
    let (document, buffers, images) =
        gltf::import_slice(bytes).context("Failed to parse VRM / glTF 2.0 binary container")?;
    let header = detect_vrm_header(&document);
    let hierarchy = parse_scene_hierarchy(&document, header.root_transform)?;
    let textures = decode_gltf_textures(&document, images);
    let mut ext = VrmExtensionData::new(parse_gltf_materials(&document));
    parse_vrm_extensions(&document, &hierarchy, &mut ext);

    let (primitives, max_vertex_world_y) =
        build_all_primitives(&document, &buffers, &hierarchy.nodes, ext.materials.len())?;
    if ext.materials.is_empty() {
        ext.materials.push(MtoonMaterialDef::default());
    }
    let draw_order = compute_primitive_draw_order(&primitives, &ext.materials);
    let framing = compute_avatar_framing(&hierarchy.nodes, &ext.humanoid, max_vertex_world_y);
    Ok(assemble_loaded_asset(
        header,
        hierarchy,
        ext,
        LoadedMeshData {
            textures,
            primitives,
            draw_order,
            framing,
        },
    ))
}

struct LoadedMeshData {
    textures: Vec<DecodedRgbaTexture>,
    primitives: Vec<VrmPrimitiveCpu>,
    draw_order: Vec<usize>,
    framing: AvatarFramingMetrics,
}

struct AssetMetadataHeader {
    is_vrm0: bool,
    root_transform: Mat4,
}

fn assemble_loaded_asset(
    header: AssetMetadataHeader,
    hierarchy: SceneHierarchy,
    ext: VrmExtensionData,
    mesh_data: LoadedMeshData,
) -> LoadedVrmAsset {
    let has_any_arkit_binds = ext.arkit_expressions.iter().any(|e| !e.binds.is_empty());
    LoadedVrmAsset {
        title: ext.title,
        is_vrm0: header.is_vrm0,
        root_transform: header.root_transform,
        nodes: hierarchy.nodes,
        topological_order: hierarchy.topological_order,
        humanoid: ext.humanoid,
        preset_expressions: ext.preset_expressions,
        arkit_expressions: ext.arkit_expressions,
        has_any_arkit_binds,
        textures: mesh_data.textures,
        materials: ext.materials,
        primitives: mesh_data.primitives,
        draw_order: mesh_data.draw_order,
        spring_colliders: ext.spring_colliders,
        spring_links: ext.spring_links,
        framing: mesh_data.framing,
    }
}

struct RawNodeGraph {
    parents: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
    local_trs: Vec<(Vec3, Quat, Vec3)>,
    node_to_mesh: Vec<Option<usize>>,
}

fn collect_node_graph(document: &gltf::Document) -> Result<RawNodeGraph> {
    let node_count = document.nodes().len();
    if node_count == 0 {
        return Err(anyhow!("VRM file contains zero scene nodes"));
    }
    let mut parents = vec![None; node_count];
    let mut children = vec![Vec::new(); node_count];
    let mut local_trs = Vec::with_capacity(node_count);
    let mut node_to_mesh = vec![None; node_count];

    for node in document.nodes() {
        let idx = node.index();
        let (t, r, s) = node.transform().decomposed();
        local_trs.push((
            Vec3::from_array(t),
            Quat::from_array(r).normalize(),
            Vec3::from_array(s),
        ));
        node_to_mesh[idx] = node.mesh().map(|m| m.index());
        for child in node.children() {
            parents[child.index()] = Some(idx);
            children[idx].push(child.index());
        }
    }
    Ok(RawNodeGraph {
        parents,
        children,
        local_trs,
        node_to_mesh,
    })
}

fn parse_scene_hierarchy(
    document: &gltf::Document,
    root_transform: Mat4,
) -> Result<SceneHierarchy> {
    let graph = collect_node_graph(document)?;
    let topological_order = build_topological_order(&graph.parents, &graph.children);
    let rest_world = compute_rest_world_matrices(
        &topological_order,
        &graph.parents,
        &graph.local_trs,
        root_transform,
    );
    let nodes = (0..graph.parents.len())
        .map(|idx| {
            let (t, r, s) = graph.local_trs[idx];
            let (_, wr, _) = rest_world[idx].to_scale_rotation_translation();
            VrmNodeDef {
                parent: graph.parents[idx],
                children: graph.children[idx].clone(),
                rest_translation: t,
                rest_rotation: r,
                rest_scale: s,
                rest_world_matrix: rest_world[idx],
                rest_world_rotation: wr.normalize(),
            }
        })
        .collect();

    Ok(SceneHierarchy {
        nodes,
        topological_order,
        node_to_mesh: graph.node_to_mesh,
    })
}

fn build_topological_order(parents: &[Option<usize>], children: &[Vec<usize>]) -> Vec<usize> {
    let node_count = parents.len();
    let mut order = Vec::with_capacity(node_count);
    let mut visited = vec![false; node_count];
    for (i, parent) in parents.iter().enumerate() {
        if parent.is_none() {
            visit_node_dfs(i, children, &mut visited, &mut order);
        }
    }
    for i in 0..node_count {
        visit_node_dfs(i, children, &mut visited, &mut order);
    }
    order
}

fn visit_node_dfs(u: usize, children: &[Vec<usize>], visited: &mut [bool], order: &mut Vec<usize>) {
    if visited[u] {
        return;
    }
    visited[u] = true;
    order.push(u);
    for &c in &children[u] {
        visit_node_dfs(c, children, visited, order);
    }
}

fn compute_rest_world_matrices(
    topo_order: &[usize],
    parents: &[Option<usize>],
    local_trs: &[(Vec3, Quat, Vec3)],
    root_transform: Mat4,
) -> Vec<Mat4> {
    let mut rest_world = vec![Mat4::IDENTITY; parents.len()];
    for &idx in topo_order {
        let (t, r, s) = local_trs[idx];
        let local = Mat4::from_scale_rotation_translation(s, r, t);
        let parent_m = parents[idx]
            .map(|p| rest_world[p])
            .unwrap_or(root_transform);
        rest_world[idx] = parent_m * local;
    }
    rest_world
}

fn decode_gltf_textures(
    document: &gltf::Document,
    images: Vec<gltf::image::Data>,
) -> Vec<DecodedRgbaTexture> {
    let gltf_images: Vec<DecodedRgbaTexture> = images.into_iter().map(convert_gltf_image).collect();
    document
        .textures()
        .map(|tex| {
            gltf_images
                .get(tex.source().index())
                .cloned()
                .unwrap_or_else(|| DecodedRgbaTexture {
                    width: 1,
                    height: 1,
                    rgba: vec![255, 255, 255, 255],
                })
        })
        .collect()
}

fn parse_vrm_extensions(
    document: &gltf::Document,
    hierarchy: &SceneHierarchy,
    ext: &mut VrmExtensionData,
) {
    if let Some(vrm1_val) = document.extension_value("VRMC_vrm") {
        parse_vrm1_extension(vrm1_val, &hierarchy.node_to_mesh, ext);
        if let Some(sb_val) = document.extension_value("VRMC_springBone") {
            parse_vrm1_springbones(sb_val, hierarchy, ext);
        }
    } else if let Some(vrm0_val) = document.extension_value("VRM") {
        parse_vrm0_extension(vrm0_val, hierarchy, ext);
    }
}

fn build_all_primitives(
    document: &gltf::Document,
    buffers: &[gltf::buffer::Data],
    nodes: &[VrmNodeDef],
    material_count: usize,
) -> Result<(Vec<VrmPrimitiveCpu>, f32)> {
    let skins = parse_skins(document, buffers);
    let mut primitives = Vec::new();
    let mut max_vertex_world_y = f32::NEG_INFINITY;

    for node in document.nodes() {
        let Some(mesh) = node.mesh() else {
            continue;
        };
        let info = PrimitiveNodeInfo {
            mesh_idx: mesh.index(),
            node_idx: node.index(),
            node_world: nodes[node.index()].rest_world_matrix,
            material_count,
        };
        let skin_opt = node.skin().and_then(|s| skins.get(s.index()));
        for prim in mesh
            .primitives()
            .filter(|p| p.mode() == gltf::mesh::Mode::Triangles)
        {
            if let Some(raw) = extract_primitive_mesh_data(&prim, buffers) {
                let (built, prim_max_y) = build_primitive_cpu(raw, &info, skin_opt, nodes);
                max_vertex_world_y = max_vertex_world_y.max(prim_max_y);
                primitives.push(built);
            }
        }
    }

    if primitives.is_empty() {
        return Err(anyhow!("VRM file contains no renderable triangle meshes"));
    }
    Ok((primitives, max_vertex_world_y))
}

fn compute_primitive_draw_order(
    primitives: &[VrmPrimitiveCpu],
    materials: &[MtoonMaterialDef],
) -> Vec<usize> {
    let mut draw_order: Vec<usize> = (0..primitives.len()).collect();
    draw_order.sort_by_key(|&prim_i| {
        let mat = &materials[primitives[prim_i].material_idx];
        let bucket = match mat.alpha_mode {
            AlphaModeKind::Opaque => 0,
            AlphaModeKind::Mask => 1,
            AlphaModeKind::Blend => 2,
        };
        (bucket, mat.render_queue, prim_i)
    });
    draw_order
}

fn convert_gltf_image(img: gltf::image::Data) -> DecodedRgbaTexture {
    let w = img.width.max(1);
    let h = img.height.max(1);
    let px_count = (w * h) as usize;
    let mut rgba = Vec::with_capacity(px_count * 4);
    decode_gltf_pixels(img.format, &img.pixels, &mut rgba);
    if rgba.len() != px_count * 4 {
        rgba.resize(px_count * 4, 255);
    }
    DecodedRgbaTexture {
        width: w,
        height: h,
        rgba,
    }
}

fn decode_gltf_pixels(format: gltf::image::Format, pixels: &[u8], rgba: &mut Vec<u8>) {
    use gltf::image::Format;
    match format {
        Format::R8G8B8A8 => rgba.extend_from_slice(pixels),
        Format::R8G8B8 => {
            for c in pixels.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        Format::R8G8 => {
            for c in pixels.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[c[0], c[0], c[0], c[1]]);
            }
        }
        Format::R8 => {
            for &v in pixels {
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        Format::R16G16B16A16 => {
            for c in pixels.as_chunks::<8>().0 {
                rgba.extend_from_slice(&[c[1], c[3], c[5], c[7]]);
            }
        }
        Format::R16G16B16 => {
            for c in pixels.as_chunks::<6>().0 {
                rgba.extend_from_slice(&[c[1], c[3], c[5], 255]);
            }
        }
        _ => {}
    }
}

fn parse_gltf_materials(document: &gltf::Document) -> Vec<MtoonMaterialDef> {
    let mut out: Vec<MtoonMaterialDef> = document
        .materials()
        .map(|mat| parse_single_gltf_material(&mat))
        .collect();
    if out.is_empty() {
        out.push(MtoonMaterialDef::default());
    }
    out
}

fn parse_single_gltf_material(mat: &gltf::Material<'_>) -> MtoonMaterialDef {
    let pbr = mat.pbr_metallic_roughness();
    let base_color = pbr.base_color_factor();
    let main_tex = pbr.base_color_texture().map(|t| t.texture().index());
    let (alpha_mode, z_write, render_queue) = match mat.alpha_mode() {
        gltf::material::AlphaMode::Opaque => (AlphaModeKind::Opaque, true, 2000),
        gltf::material::AlphaMode::Mask => (AlphaModeKind::Mask, true, 2450),
        gltf::material::AlphaMode::Blend => (AlphaModeKind::Blend, false, 3000),
    };
    let mut def = MtoonMaterialDef {
        base_color,
        main_tex,
        shade_color: [
            base_color[0] * 0.80,
            base_color[1] * 0.76,
            base_color[2] * 0.82,
        ],
        shade_tex: main_tex,
        double_sided: mat.double_sided(),
        alpha_cutoff: mat.alpha_cutoff().unwrap_or(0.5),
        alpha_mode,
        z_write,
        render_queue,
        ..MtoonMaterialDef::default()
    };
    if let Some(mtoon) = mat.extension_value("VRMC_materials_mtoon") {
        apply_mtoon1_shading(&mut def, mtoon);
        apply_mtoon1_outline_and_queue(&mut def, mtoon);
    }
    def
}

fn json_vec3_array(val: &serde_json::Value, key: &str) -> Option<[f32; 3]> {
    val.get(key)
        .and_then(|v| serde_json::from_value::<[f32; 3]>(v.clone()).ok())
}

fn json_tex_index(val: &serde_json::Value, key: &str) -> Option<usize> {
    val.get(key)
        .and_then(|v| v.get("index"))
        .and_then(|v| v.as_u64())
        .map(|i| i as usize)
}

fn json_f32(val: &serde_json::Value, key: &str) -> Option<f32> {
    val.get(key).and_then(|v| v.as_f64()).map(|f| f as f32)
}

fn apply_mtoon1_shading(def: &mut MtoonMaterialDef, mtoon: &serde_json::Value) {
    if let Some(sc) = json_vec3_array(mtoon, "shadeColorFactor") {
        def.shade_color = sc;
    }
    if let Some(idx) = json_tex_index(mtoon, "shadeMultiplyTexture") {
        def.shade_tex = Some(idx);
    }
    if let Some(shift) = json_f32(mtoon, "shadingShiftFactor") {
        def.shading_shift = shift;
    }
    if let Some(toony) = json_f32(mtoon, "shadingToonyFactor") {
        def.shading_toony = toony;
    }
    if let Some(mc_idx) = json_tex_index(mtoon, "matcapTexture") {
        def.matcap_tex = Some(mc_idx);
        def.matcap_factor = [1.0, 1.0, 1.0];
    }
    if let Some(mcf) = json_vec3_array(mtoon, "matcapFactor") {
        def.matcap_factor = mcf;
    }
    if let Some(rc) = json_vec3_array(mtoon, "parametricRimColorFactor") {
        def.rim_color = rc;
    }
    if let Some(rp) = json_f32(mtoon, "parametricRimFresnelPowerFactor") {
        def.rim_fresnel_power = rp;
    }
    if let Some(rl) = json_f32(mtoon, "parametricRimLiftFactor") {
        def.rim_lift = rl;
    }
}

fn apply_mtoon1_outline_and_queue(def: &mut MtoonMaterialDef, mtoon: &serde_json::Value) {
    if let Some(zw) = mtoon.get("transparentWithZWrite").and_then(|v| v.as_bool()) {
        apply_mtoon1_zwrite(def, zw);
    }
    if let Some(rq_off) = mtoon
        .get("renderQueueOffsetNumber")
        .and_then(|v| v.as_i64())
    {
        def.render_queue += rq_off as i32;
    }
    def.outline_mode = match mtoon.get("outlineWidthMode").and_then(|v| v.as_str()) {
        Some("worldCoordinates") => OutlineModeKind::World,
        Some("screenCoordinates") => OutlineModeKind::Screen,
        _ => OutlineModeKind::None,
    };
    if let Some(ow) = json_f32(mtoon, "outlineWidthFactor") {
        def.outline_width = ow;
    }
    if let Some(oc) = json_vec3_array(mtoon, "outlineColorFactor") {
        def.outline_color = [oc[0], oc[1], oc[2], 1.0];
    }
    if let Some(olm) = json_f32(mtoon, "outlineLightingMixFactor") {
        def.outline_lighting_mix = olm;
    }
}

fn apply_mtoon1_zwrite(def: &mut MtoonMaterialDef, zw: bool) {
    if def.alpha_mode != AlphaModeKind::Blend {
        return;
    }
    def.z_write = zw;
    if zw {
        def.render_queue = 2550;
    }
}

fn assign_humanoid_bone(table: &mut HumanoidBoneTable, name: &str, node: usize) {
    match name.trim().to_ascii_lowercase().as_str() {
        "hips" => table.hips = Some(node),
        "spine" => table.spine = Some(node),
        "chest" => table.chest = Some(node),
        "upperchest" | "upper_chest" => table.upper_chest = Some(node),
        "neck" => table.neck = Some(node),
        "head" => table.head = Some(node),
        "lefteye" | "left_eye" => table.left_eye = Some(node),
        "righteye" | "right_eye" => table.right_eye = Some(node),
        "leftshoulder" | "left_shoulder" => table.left_shoulder = Some(node),
        "rightshoulder" | "right_shoulder" => table.right_shoulder = Some(node),
        "leftupperarm" | "left_upper_arm" => table.left_upper_arm = Some(node),
        "rightupperarm" | "right_upper_arm" => table.right_upper_arm = Some(node),
        "leftlowerarm" | "left_lower_arm" => table.left_lower_arm = Some(node),
        "rightlowerarm" | "right_lower_arm" => table.right_lower_arm = Some(node),
        _ => {}
    }
}

fn parse_vrm1_extension(
    val: &serde_json::Value,
    node_to_mesh: &[Option<usize>],
    out: &mut VrmExtensionData,
) {
    if let Some(name) = val
        .get("meta")
        .and_then(|m| m.get("name"))
        .and_then(|n| n.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        out.title = name.trim().to_string();
    }
    parse_vrm1_humanoid(val, &mut out.humanoid);
    if let Some(exprs) = val.get("expressions") {
        parse_vrm1_expressions(exprs, node_to_mesh, out);
    }
}

fn parse_vrm1_humanoid(val: &serde_json::Value, humanoid: &mut HumanoidBoneTable) {
    let Some(bones_obj) = val
        .get("humanoid")
        .and_then(|h| h.get("humanBones"))
        .and_then(|b| b.as_object())
    else {
        return;
    };
    for (bone_name, bone_val) in bones_obj {
        if let Some(node_idx) = bone_val.get("node").and_then(|n| n.as_u64()) {
            assign_humanoid_bone(humanoid, bone_name, node_idx as usize);
        }
    }
}

fn parse_vrm1_expressions(
    exprs: &serde_json::Value,
    node_to_mesh: &[Option<usize>],
    out: &mut VrmExtensionData,
) {
    if let Some(preset_obj) = exprs.get("preset").and_then(|v| v.as_object()) {
        for (name, ev) in preset_obj {
            if let Some(slot) = VrmPresetExpression::from_vrm_name(name) {
                out.preset_expressions[slot as usize] =
                    parse_vrm1_expression_binding(ev, node_to_mesh);
            }
        }
    }
    if let Some(custom_obj) = exprs.get("custom").and_then(|v| v.as_object()) {
        for (name, ev) in custom_obj {
            if let Some(slot) = ArkitBlendshape::from_name_relaxed(name) {
                out.arkit_expressions[slot as usize] =
                    parse_vrm1_expression_binding(ev, node_to_mesh);
            }
        }
    }
}

fn parse_vrm1_expression_binding(
    expr_val: &serde_json::Value,
    node_to_mesh: &[Option<usize>],
) -> ExpressionBinding {
    let binds = expr_val
        .get("morphTargetBinds")
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|b| parse_vrm1_morph_bind(b, node_to_mesh))
                .collect()
        })
        .unwrap_or_default();
    ExpressionBinding {
        is_binary: expr_val
            .get("isBinary")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        override_blink: expr_val
            .get("overrideBlink")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s != "none"),
        override_mouth: expr_val
            .get("overrideMouth")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s != "none"),
        binds,
    }
}

fn parse_vrm1_morph_bind(
    b: &serde_json::Value,
    node_to_mesh: &[Option<usize>],
) -> Option<MorphBindDef> {
    let node_idx = b.get("node").and_then(|v| v.as_u64())? as usize;
    let target_idx = b.get("index").and_then(|v| v.as_u64())? as usize;
    let mesh_idx = (*node_to_mesh.get(node_idx)?)?;
    let weight = b.get("weight").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
    Some(MorphBindDef {
        mesh_idx,
        target_idx,
        weight: weight.clamp(0.0, 1.0),
    })
}

fn parse_vrm1_springbones(
    sb_val: &serde_json::Value,
    hierarchy: &SceneHierarchy,
    out: &mut VrmExtensionData,
) {
    if let Some(cols) = sb_val.get("colliders").and_then(|v| v.as_array()) {
        out.spring_colliders
            .extend(cols.iter().filter_map(parse_vrm1_collider));
    }
    let collider_groups = parse_vrm1_collider_groups(sb_val, out.spring_colliders.len());
    if let Some(springs) = sb_val.get("springs").and_then(|v| v.as_array()) {
        for sp in springs {
            parse_vrm1_spring_chain(
                sp,
                &collider_groups,
                &hierarchy.nodes,
                &mut out.spring_links,
            );
        }
    }
    sort_links_topologically(&mut out.spring_links, &hierarchy.topological_order);
}

fn parse_vrm1_collider(c: &serde_json::Value) -> Option<SpringColliderDef> {
    let node_idx = c.get("node").and_then(|v| v.as_u64())? as usize;
    let shape_obj = c.get("shape")?;
    let shape = parse_vrm1_collider_shape(shape_obj)?;
    Some(SpringColliderDef { node_idx, shape })
}

fn parse_vrm1_collider_shape(shape_obj: &serde_json::Value) -> Option<SpringColliderShape> {
    if let Some(sp) = shape_obj.get("sphere") {
        let offset = json_vec3_array(sp, "offset")
            .map(Vec3::from_array)
            .unwrap_or(Vec3::ZERO);
        let radius = json_f32(sp, "radius").unwrap_or(0.0);
        return Some(SpringColliderShape::Sphere { offset, radius });
    }
    let cap = shape_obj.get("capsule")?;
    let offset = json_vec3_array(cap, "offset")
        .map(Vec3::from_array)
        .unwrap_or(Vec3::ZERO);
    let tail = json_vec3_array(cap, "tail")
        .map(Vec3::from_array)
        .unwrap_or(offset);
    let radius = json_f32(cap, "radius").unwrap_or(0.0);
    Some(SpringColliderShape::Capsule {
        offset,
        tail,
        radius,
    })
}

fn parse_vrm1_collider_groups(
    sb_val: &serde_json::Value,
    collider_count: usize,
) -> Vec<Vec<usize>> {
    sb_val
        .get("colliderGroups")
        .and_then(|v| v.as_array())
        .map(|cgs| {
            cgs.iter()
                .map(|cg| {
                    cg.get("colliders")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_u64().map(|u| u as usize))
                                .filter(|&i| i < collider_count)
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

fn collect_unique_group_colliders(
    val: &serde_json::Value,
    collider_groups: &[Vec<usize>],
) -> Vec<usize> {
    let mut active_cols = Vec::new();
    let Some(cg_refs) = val.get("colliderGroups").and_then(|v| v.as_array()) else {
        return active_cols;
    };
    for group in cg_refs
        .iter()
        .filter_map(|r| r.as_u64().and_then(|u| collider_groups.get(u as usize)))
    {
        for &ci in group {
            if !active_cols.contains(&ci) {
                active_cols.push(ci);
            }
        }
    }
    active_cols
}

fn parse_vrm1_spring_chain(
    sp: &serde_json::Value,
    collider_groups: &[Vec<usize>],
    nodes: &[VrmNodeDef],
    out_links: &mut Vec<SpringJointLink>,
) {
    let Some(joints) = sp.get("joints").and_then(|v| v.as_array()) else {
        return;
    };
    if joints.len() < 2 {
        return;
    }
    let active_cols = collect_unique_group_colliders(sp, collider_groups);
    for pair in joints.windows(2) {
        if let Some(link) = build_vrm1_joint_link(&pair[0], &pair[1], nodes, &active_cols) {
            out_links.push(link);
        }
    }
}

fn parse_vrm1_gravity_dir(j_cur: &serde_json::Value) -> Vec3 {
    j_cur
        .get("gravityDir")
        .and_then(|v| serde_json::from_value::<Vec3OrXyz>(v.clone()).ok())
        .map(|g| g.to_vec3().normalize_or_zero())
        .unwrap_or(Vec3::NEG_Y)
}

fn build_vrm1_joint_link(
    j_cur: &serde_json::Value,
    j_next: &serde_json::Value,
    nodes: &[VrmNodeDef],
    active_cols: &[usize],
) -> Option<SpringJointLink> {
    let n_cur = j_cur.get("node").and_then(|v| v.as_u64())? as usize;
    let n_next = j_next.get("node").and_then(|v| v.as_u64())? as usize;
    let cur_node = nodes.get(n_cur)?;
    let next_pos = nodes
        .get(n_next)?
        .rest_world_matrix
        .transform_point3(Vec3::ZERO);
    let tail_in_cur = cur_node
        .rest_world_matrix
        .inverse()
        .transform_point3(next_pos);
    let len = tail_in_cur.length();
    if len < 1e-4 {
        return None;
    }
    Some(SpringJointLink {
        node_idx: n_cur,
        parent_node_idx: cur_node.parent,
        local_rest_pos: cur_node.rest_translation,
        local_rest_rot: cur_node.rest_rotation,
        local_rest_scale: cur_node.rest_scale,
        local_bone_axis: tail_in_cur / len,
        bone_length: len,
        stiffness: json_f32(j_cur, "stiffness").unwrap_or(1.0),
        gravity_power: json_f32(j_cur, "gravityPower").unwrap_or(0.0),
        gravity_dir: parse_vrm1_gravity_dir(j_cur),
        drag_force: json_f32(j_cur, "dragForce").unwrap_or(0.4),
        hit_radius: json_f32(j_cur, "hitRadius").unwrap_or(0.0),
        collider_indices: active_cols.to_vec(),
    })
}

fn parse_vrm0_extension(
    val: &serde_json::Value,
    hierarchy: &SceneHierarchy,
    out: &mut VrmExtensionData,
) {
    if let Some(t) = val
        .get("meta")
        .and_then(|m| m.get("title"))
        .and_then(|n| n.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        out.title = t.trim().to_string();
    }
    parse_vrm0_humanoid(val, &mut out.humanoid);
    parse_vrm0_blendshapes(val, out);
    parse_vrm0_materials(val, &mut out.materials);
    if let Some(sec) = val.get("secondaryAnimation") {
        parse_vrm0_secondary_animation(sec, hierarchy, out);
    }
    sort_links_topologically(&mut out.spring_links, &hierarchy.topological_order);
}

fn parse_vrm0_humanoid(val: &serde_json::Value, humanoid: &mut HumanoidBoneTable) {
    let Some(bones_arr) = val
        .get("humanoid")
        .and_then(|h| h.get("humanBones"))
        .and_then(|b| b.as_array())
    else {
        return;
    };
    for b in bones_arr {
        if let (Some(name), Some(node_idx)) = (
            b.get("bone").and_then(|v| v.as_str()),
            b.get("node").and_then(|v| v.as_u64()),
        ) {
            assign_humanoid_bone(humanoid, name, node_idx as usize);
        }
    }
}

fn parse_vrm0_blendshapes(val: &serde_json::Value, out: &mut VrmExtensionData) {
    let Some(groups) = val
        .get("blendShapeMaster")
        .and_then(|m| m.get("blendShapeGroups"))
        .and_then(|g| g.as_array())
    else {
        return;
    };
    for g in groups {
        let Some(binding) = parse_vrm0_blendshape_group(g) else {
            continue;
        };
        let preset_name = g.get("presetName").and_then(|v| v.as_str()).unwrap_or("");
        let custom_name = g.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(slot) = VrmPresetExpression::from_vrm_name(preset_name)
            .or_else(|| VrmPresetExpression::from_vrm_name(custom_name))
        {
            if out.preset_expressions[slot as usize].binds.is_empty() {
                out.preset_expressions[slot as usize] = binding.clone();
            }
        }
        if let Some(arkit_slot) = ArkitBlendshape::from_name_relaxed(custom_name) {
            out.arkit_expressions[arkit_slot as usize] = binding;
        }
    }
}

fn parse_vrm0_blendshape_group(g: &serde_json::Value) -> Option<ExpressionBinding> {
    let binds: Vec<MorphBindDef> = g
        .get("binds")
        .and_then(|v| v.as_array())?
        .iter()
        .filter_map(|b| {
            let mesh_idx = b.get("mesh").and_then(|v| v.as_u64())? as usize;
            let target_idx = b.get("index").and_then(|v| v.as_u64())? as usize;
            let weight_pct = b.get("weight").and_then(|v| v.as_f64()).unwrap_or(100.0);
            Some(MorphBindDef {
                mesh_idx,
                target_idx,
                weight: ((weight_pct as f32) * 0.01).clamp(0.0, 1.0),
            })
        })
        .collect();
    if binds.is_empty() {
        return None;
    }
    Some(ExpressionBinding {
        binds,
        is_binary: g.get("isBinary").and_then(|v| v.as_bool()).unwrap_or(false),
        override_blink: false,
        override_mouth: false,
    })
}

fn parse_vrm0_materials(val: &serde_json::Value, materials: &mut [MtoonMaterialDef]) {
    let Some(mat_props) = val.get("materialProperties").and_then(|v| v.as_array()) else {
        return;
    };
    for (def, mp) in materials.iter_mut().zip(mat_props) {
        apply_vrm0_material_props(def, mp);
    }
}

fn vrm0_prop_f32(mp: &serde_json::Value, key: &str) -> Option<f32> {
    mp.get("floatProperties")
        .and_then(|m| m.get(key))
        .and_then(|v| v.as_f64())
        .map(|x| x as f32)
}

fn vrm0_prop_v4(mp: &serde_json::Value, key: &str) -> Option<[f32; 4]> {
    mp.get("vectorProperties")
        .and_then(|m| m.get(key))
        .and_then(|v| serde_json::from_value::<[f32; 4]>(v.clone()).ok())
}

fn vrm0_prop_tex(mp: &serde_json::Value, key: &str) -> Option<usize> {
    mp.get("textureProperties")
        .and_then(|m| m.get(key))
        .and_then(|v| v.as_u64())
        .map(|u| u as usize)
}

fn apply_vrm0_material_props(def: &mut MtoonMaterialDef, mp: &serde_json::Value) {
    if let Some(rq) = mp.get("renderQueue").and_then(|v| v.as_i64()) {
        def.render_queue = rq as i32;
    }
    let shader = mp.get("shader").and_then(|v| v.as_str()).unwrap_or("");
    if !shader.contains("MToon") && !shader.contains("Unlit") {
        return;
    }
    apply_vrm0_mtoon_surface(def, mp);
    apply_vrm0_mtoon_blend_and_outline(def, mp, shader);
}

fn apply_vrm0_mtoon_surface(def: &mut MtoonMaterialDef, mp: &serde_json::Value) {
    if let Some(c) = vrm0_prop_v4(mp, "_Color") {
        def.base_color = c;
    }
    if let Some(st) = vrm0_prop_v4(mp, "_MainTex") {
        def.uv_transform = st;
    }
    if let Some(mt) = vrm0_prop_tex(mp, "_MainTex") {
        def.main_tex = Some(mt);
    }
    if let Some(sc) = vrm0_prop_v4(mp, "_ShadeColor") {
        def.shade_color = [sc[0], sc[1], sc[2]];
    }
    def.shade_tex = vrm0_prop_tex(mp, "_ShadeTexture").or(def.main_tex);
    if let Some(shift) = vrm0_prop_f32(mp, "_ShadeShift") {
        def.shading_shift = shift;
    }
    if let Some(toony) = vrm0_prop_f32(mp, "_ShadeToony") {
        def.shading_toony = toony;
    }
    if let Some(mc) = vrm0_prop_tex(mp, "_SphereAdd") {
        def.matcap_tex = Some(mc);
        def.matcap_factor = [1.0, 1.0, 1.0];
    }
    if let Some(rc) = vrm0_prop_v4(mp, "_RimColor") {
        def.rim_color = [rc[0], rc[1], rc[2]];
    }
    if let Some(rp) = vrm0_prop_f32(mp, "_RimFresnelPower") {
        def.rim_fresnel_power = rp;
    }
    if let Some(rl) = vrm0_prop_f32(mp, "_RimLift") {
        def.rim_lift = rl;
    }
}

fn apply_vrm0_mtoon_blend_and_outline(
    def: &mut MtoonMaterialDef,
    mp: &serde_json::Value,
    shader: &str,
) {
    if let Some(cull) = vrm0_prop_f32(mp, "_CullMode") {
        def.double_sided = (cull as i32) == 0;
    }
    if let Some(cut) = vrm0_prop_f32(mp, "_Cutoff") {
        def.alpha_cutoff = cut;
    }
    if let Some(bm) = vrm0_prop_f32(mp, "_BlendMode") {
        apply_vrm0_blend_mode(def, bm.round() as i32);
    }
    if shader.contains("UnlitTransparentZWrite") {
        def.alpha_mode = AlphaModeKind::Blend;
        def.z_write = true;
    }
    apply_vrm0_outline_props(def, mp);
}

fn apply_vrm0_blend_mode(def: &mut MtoonMaterialDef, mode: i32) {
    match mode {
        0 => {
            def.alpha_mode = AlphaModeKind::Opaque;
            def.z_write = true;
        }
        1 => {
            def.alpha_mode = AlphaModeKind::Mask;
            def.z_write = true;
        }
        2 => {
            def.alpha_mode = AlphaModeKind::Blend;
            def.z_write = false;
        }
        3 => {
            def.alpha_mode = AlphaModeKind::Blend;
            def.z_write = true;
        }
        _ => {}
    }
}

fn apply_vrm0_outline_props(def: &mut MtoonMaterialDef, mp: &serde_json::Value) {
    let ow_mode = vrm0_prop_f32(mp, "_OutlineWidthMode")
        .unwrap_or(0.0)
        .round() as i32;
    let ow_raw = vrm0_prop_f32(mp, "_OutlineWidth").unwrap_or(0.0);
    match ow_mode {
        1 if ow_raw > 0.0 => {
            def.outline_mode = OutlineModeKind::World;
            def.outline_width = ow_raw * 0.01;
        }
        2 if ow_raw > 0.0 => {
            def.outline_mode = OutlineModeKind::Screen;
            def.outline_width = ow_raw * 0.005;
        }
        _ => def.outline_mode = OutlineModeKind::None,
    }
    if let Some(oc) = vrm0_prop_v4(mp, "_OutlineColor") {
        def.outline_color = oc;
    }
    let oc_mode = vrm0_prop_f32(mp, "_OutlineColorMode")
        .unwrap_or(0.0)
        .round() as i32;
    def.outline_lighting_mix = if oc_mode == 1 {
        vrm0_prop_f32(mp, "_OutlineLightingMix").unwrap_or(1.0)
    } else {
        0.0
    };
}

struct SpringBoneGroupParams {
    stiffness: f32,
    gravity_power: f32,
    gravity_dir: Vec3,
    drag_force: f32,
    hit_radius: f32,
    colliders: Vec<usize>,
}

fn parse_vrm0_secondary_animation(
    sec: &serde_json::Value,
    hierarchy: &SceneHierarchy,
    out: &mut VrmExtensionData,
) {
    let group_map = parse_vrm0_collider_groups(sec, &mut out.spring_colliders);
    let Some(bgs) = sec.get("boneGroups").and_then(|v| v.as_array()) else {
        return;
    };
    for bg in bgs {
        parse_vrm0_bone_group(bg, &group_map, &hierarchy.nodes, &mut out.spring_links);
    }
}

fn parse_vrm0_collider_groups(
    sec: &serde_json::Value,
    out_colliders: &mut Vec<SpringColliderDef>,
) -> Vec<Vec<usize>> {
    let Some(cgs) = sec.get("colliderGroups").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    cgs.iter()
        .map(|cg| parse_single_vrm0_collider_group(cg, out_colliders))
        .collect()
}

fn parse_single_vrm0_collider_group(
    cg: &serde_json::Value,
    out_colliders: &mut Vec<SpringColliderDef>,
) -> Vec<usize> {
    let Some(node_idx) = cg.get("node").and_then(|v| v.as_u64()) else {
        return Vec::new();
    };
    let Some(cols) = cg.get("colliders").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    cols.iter()
        .map(|c| {
            let offset = c
                .get("offset")
                .and_then(|v| serde_json::from_value::<Vec3OrXyz>(v.clone()).ok())
                .map(|o| o.to_vec3())
                .unwrap_or(Vec3::ZERO);
            let radius = json_f32(c, "radius").unwrap_or(0.0);
            let idx = out_colliders.len();
            out_colliders.push(SpringColliderDef {
                node_idx: node_idx as usize,
                shape: SpringColliderShape::Sphere { offset, radius },
            });
            idx
        })
        .collect()
}

fn parse_vrm0_bone_group(
    bg: &serde_json::Value,
    group_map: &[Vec<usize>],
    nodes: &[VrmNodeDef],
    out_links: &mut Vec<SpringJointLink>,
) {
    let raw_grav = bg
        .get("gravityDir")
        .and_then(|v| serde_json::from_value::<Vec3OrXyz>(v.clone()).ok())
        .map(|g| g.to_vec3())
        .unwrap_or(Vec3::NEG_Y);
    let params = SpringBoneGroupParams {
        stiffness: bg
            .get("stiffiness")
            .or_else(|| bg.get("stiffness"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0) as f32,
        gravity_power: json_f32(bg, "gravityPower").unwrap_or(0.0),
        gravity_dir: Vec3::new(-raw_grav.x, raw_grav.y, -raw_grav.z).normalize_or_zero(),
        drag_force: json_f32(bg, "dragForce").unwrap_or(0.4),
        hit_radius: json_f32(bg, "hitRadius").unwrap_or(0.02),
        colliders: collect_unique_group_colliders(bg, group_map),
    };
    let Some(roots) = bg.get("bones").and_then(|v| v.as_array()) else {
        return;
    };
    for root_idx in roots.iter().filter_map(|r| r.as_u64().map(|u| u as usize)) {
        add_vrm0_spring_subtree(root_idx, nodes, &params, out_links);
    }
}

fn resolve_vrm0_bone_axis(node: &VrmNodeDef, nodes: &[VrmNodeDef]) -> (Vec3, f32) {
    if let Some(&first_child) = node.children.first() {
        let child_pos = nodes[first_child].rest_translation;
        let len = child_pos.length();
        return if len > 1e-4 {
            (child_pos / len, len)
        } else {
            (Vec3::NEG_Y, 0.07)
        };
    }
    let dir = node.rest_translation.normalize_or_zero();
    let axis = if dir.length_squared() > 1e-4 {
        dir
    } else {
        Vec3::NEG_Y
    };
    (axis, 0.07)
}

fn add_vrm0_spring_subtree(
    node_idx: usize,
    nodes: &[VrmNodeDef],
    params: &SpringBoneGroupParams,
    out_links: &mut Vec<SpringJointLink>,
) {
    let Some(node) = nodes.get(node_idx) else {
        return;
    };
    let (local_axis, bone_len) = resolve_vrm0_bone_axis(node, nodes);
    if !out_links.iter().any(|l| l.node_idx == node_idx) {
        out_links.push(SpringJointLink {
            node_idx,
            parent_node_idx: node.parent,
            local_rest_pos: node.rest_translation,
            local_rest_rot: node.rest_rotation,
            local_rest_scale: node.rest_scale,
            local_bone_axis: local_axis,
            bone_length: bone_len,
            stiffness: params.stiffness,
            gravity_power: params.gravity_power,
            gravity_dir: params.gravity_dir,
            drag_force: params.drag_force,
            hit_radius: params.hit_radius,
            collider_indices: params.colliders.clone(),
        });
    }
    for &child in &node.children {
        add_vrm0_spring_subtree(child, nodes, params, out_links);
    }
}

fn sort_links_topologically(links: &mut [SpringJointLink], topo_order: &[usize]) {
    let mut rank = vec![usize::MAX; topo_order.len() + 1];
    for (pos, &n) in topo_order.iter().enumerate() {
        if n < rank.len() {
            rank[n] = pos;
        }
    }
    links.sort_by_key(|l| rank.get(l.node_idx).copied().unwrap_or(usize::MAX));
}

struct ParsedSkin {
    joints: Vec<(usize, Mat4)>,
}

fn parse_skins(document: &gltf::Document, buffers: &[gltf::buffer::Data]) -> Vec<ParsedSkin> {
    let mut out = Vec::with_capacity(document.skins().len());
    for skin in document.skins() {
        let reader = skin.reader(|buffer| Some(&buffers[buffer.index()]));
        let ibms: Vec<Mat4> = reader
            .read_inverse_bind_matrices()
            .map(|it| it.map(|m| Mat4::from_cols_array_2d(&m)).collect())
            .unwrap_or_default();
        let mut joints = Vec::with_capacity(skin.joints().len());
        for (i, joint_node) in skin.joints().enumerate() {
            let ibm = ibms.get(i).copied().unwrap_or(Mat4::IDENTITY);
            joints.push((joint_node.index(), ibm));
        }
        out.push(ParsedSkin { joints });
    }
    out
}

struct PrimitiveNodeInfo {
    mesh_idx: usize,
    node_idx: usize,
    node_world: Mat4,
    material_count: usize,
}

struct RawPrimitiveData {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    raw_joints: Vec<[u16; 4]>,
    raw_weights: Vec<[f32; 4]>,
    indices: Vec<u32>,
    morphs: Option<MorphDeltaArrayCpu>,
    morph_target_count: usize,
    raw_material_idx: Option<usize>,
}

struct RemappedSkin {
    joint_nodes: Vec<(usize, Mat4)>,
    joints: Vec<[u16; 4]>,
}

struct PrimitiveSkinAttrs {
    joints: Vec<[u16; 4]>,
    weights: Vec<[f32; 4]>,
}

fn read_primitive_skin_attrs<'a, 's, F>(
    reader: &gltf::mesh::Reader<'a, 's, F>,
    v_count: usize,
) -> PrimitiveSkinAttrs
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    PrimitiveSkinAttrs {
        joints: reader
            .read_joints(0)
            .map_or_else(|| vec![[0; 4]; v_count], |j| j.into_u16().collect()),
        weights: reader
            .read_weights(0)
            .map_or_else(|| vec![[0.0; 4]; v_count], |w| w.into_f32().collect()),
    }
}

fn extract_primitive_mesh_data(
    prim: &gltf::Primitive<'_>,
    buffers: &[gltf::buffer::Data],
) -> Option<RawPrimitiveData> {
    let reader = prim.reader(|buffer| Some(&buffers[buffer.index()]));
    let positions: Vec<[f32; 3]> = reader.read_positions()?.collect();
    let v_count = positions.len();
    if v_count == 0 {
        return None;
    }
    let indices: Vec<u32> = reader
        .read_indices()
        .map_or_else(|| (0..v_count as u32).collect(), |r| r.into_u32().collect());
    if indices.len() < 3 {
        return None;
    }
    let morph_targets: Vec<_> = reader.read_morph_targets().collect();
    let morph_target_count = morph_targets.len();
    let skin = read_primitive_skin_attrs(&reader, v_count);
    Some(RawPrimitiveData {
        positions,
        normals: reader
            .read_normals()
            .map_or_else(|| vec![[0.0, 0.0, 1.0]; v_count], Iterator::collect),
        uvs: reader
            .read_tex_coords(0)
            .map_or_else(|| vec![[0.0, 0.0]; v_count], |tc| tc.into_f32().collect()),
        raw_joints: skin.joints,
        raw_weights: skin.weights,
        indices,
        morphs: pack_morph_targets(morph_targets, v_count),
        morph_target_count,
        raw_material_idx: prim.material().index(),
    })
}

fn build_primitive_cpu(
    mut raw: RawPrimitiveData,
    info: &PrimitiveNodeInfo,
    skin_opt: Option<&ParsedSkin>,
    nodes: &[VrmNodeDef],
) -> (VrmPrimitiveCpu, f32) {
    let remapped = remap_primitive_skin_joints(skin_opt, raw.raw_joints, &mut raw.raw_weights);
    let vertices: Vec<VrmVertex> = (0..raw.positions.len())
        .map(|v_i| VrmVertex {
            pos: raw.positions[v_i],
            norm: *raw.normals.get(v_i).unwrap_or(&[0.0, 0.0, 1.0]),
            uv: *raw.uvs.get(v_i).unwrap_or(&[0.0, 0.0]),
            joints: remapped.joints[v_i],
            weights: raw.raw_weights[v_i],
        })
        .collect();
    let max_y =
        compute_primitive_max_world_y(&vertices, &remapped.joint_nodes, nodes, info.node_world);
    let material_idx = raw
        .raw_material_idx
        .filter(|&i| i < info.material_count)
        .unwrap_or(0);

    (
        VrmPrimitiveCpu {
            mesh_idx: info.mesh_idx,
            node_idx: info.node_idx,
            material_idx,
            vertices,
            indices: raw.indices,
            joint_nodes: remapped.joint_nodes,
            morphs: raw.morphs,
            morph_target_count: raw.morph_target_count,
        },
        max_y,
    )
}

fn remap_primitive_skin_joints(
    skin_opt: Option<&ParsedSkin>,
    raw_joints: Vec<[u16; 4]>,
    raw_weights: &mut [[f32; 4]],
) -> RemappedSkin {
    let Some(skin) = skin_opt else {
        return RemappedSkin {
            joint_nodes: Vec::new(),
            joints: vec![[0u16; 4]; raw_joints.len()],
        };
    };
    if skin.joints.len() <= MAX_JOINTS_PER_PRIMITIVE {
        return RemappedSkin {
            joint_nodes: skin.joints.clone(),
            joints: raw_joints,
        };
    }
    compact_skin_joints(skin, &raw_joints, raw_weights)
}

struct SkinRemapScratch {
    remap: HashMap<u16, u16>,
    joint_nodes: Vec<(usize, Mat4)>,
}

impl SkinRemapScratch {
    fn map_slot(&mut self, skin: &ParsedSkin, orig: u16, weight: &mut f32) -> u16 {
        if *weight <= 1e-5 {
            return 0;
        }
        if let Some(&mapped) = self.remap.get(&orig) {
            return mapped;
        }
        if self.joint_nodes.len() >= MAX_JOINTS_PER_PRIMITIVE {
            *weight = 0.0;
            return 0;
        }
        let Some(&entry) = skin.joints.get(orig as usize) else {
            return 0;
        };
        let new_idx = self.joint_nodes.len() as u16;
        self.joint_nodes.push(entry);
        self.remap.insert(orig, new_idx);
        new_idx
    }
}

fn compact_skin_joints(
    skin: &ParsedSkin,
    raw_joints: &[[u16; 4]],
    raw_weights: &mut [[f32; 4]],
) -> RemappedSkin {
    let mut scratch = SkinRemapScratch {
        remap: HashMap::new(),
        joint_nodes: Vec::new(),
    };
    let mut remapped_joints = vec![[0u16; 4]; raw_joints.len()];

    for (v_i, (orig_j, dst_j)) in raw_joints.iter().zip(&mut remapped_joints).enumerate() {
        for slot in 0..4 {
            dst_j[slot] = scratch.map_slot(skin, orig_j[slot], &mut raw_weights[v_i][slot]);
        }
    }
    RemappedSkin {
        joint_nodes: scratch.joint_nodes,
        joints: remapped_joints,
    }
}

fn compute_primitive_max_world_y(
    vertices: &[VrmVertex],
    joint_nodes: &[(usize, Mat4)],
    nodes: &[VrmNodeDef],
    node_world: Mat4,
) -> f32 {
    vertices
        .iter()
        .map(|v| eval_vertex_rest_world_pos(v, joint_nodes, nodes, node_world).y)
        .filter(|y| y.is_finite())
        .fold(f32::NEG_INFINITY, f32::max)
}

fn eval_vertex_rest_world_pos(
    v: &VrmVertex,
    joint_nodes: &[(usize, Mat4)],
    nodes: &[VrmNodeDef],
    node_world: Mat4,
) -> Vec3 {
    let local_p = Vec3::from_array(v.pos);
    let w_sum = v.weights[0] + v.weights[1] + v.weights[2] + v.weights[3];
    if joint_nodes.is_empty() || w_sum <= 1e-4 {
        return node_world.transform_point3(local_p);
    }
    let mut acc = Vec4::ZERO;
    for s in 0..4 {
        if v.weights[s] <= 1e-5 {
            continue;
        }
        if let Some(&(jn, ibm)) = joint_nodes.get(v.joints[s] as usize) {
            let m = nodes[jn].rest_world_matrix * ibm;
            acc += m * local_p.extend(1.0) * (v.weights[s] / w_sum);
        }
    }
    acc.truncate()
}

type GltfMorphTarget<'a> = (
    Option<gltf::accessor::Iter<'a, [f32; 3]>>,
    Option<gltf::accessor::Iter<'a, [f32; 3]>>,
    Option<gltf::accessor::Iter<'a, [f32; 3]>>,
);

fn pack_morph_targets(
    morph_targets: Vec<GltfMorphTarget<'_>>,
    v_count: usize,
) -> Option<MorphDeltaArrayCpu> {
    let morph_target_count = morph_targets.len();
    if morph_target_count == 0 {
        return None;
    }
    let total_texels_per_layer = v_count * 2;
    let tex_w = MORPH_TEX_WIDTH.min(total_texels_per_layer.max(2));
    let tex_h = total_texels_per_layer.div_ceil(tex_w).max(1);
    let layer_floats = tex_w * tex_h * 4;
    let mut data = vec![0.0f32; layer_floats * morph_target_count];

    for (layer_idx, (pos_disp_opt, norm_disp_opt, _)) in morph_targets.into_iter().enumerate() {
        let layer_slice = &mut data[layer_idx * layer_floats..(layer_idx + 1) * layer_floats];
        if let Some(pos_it) = pos_disp_opt {
            write_morph_channel(layer_slice, pos_it.take(v_count), 0);
        }
        if let Some(norm_it) = norm_disp_opt {
            write_morph_channel(layer_slice, norm_it.take(v_count), 1);
        }
    }

    Some(MorphDeltaArrayCpu {
        width: tex_w as u32,
        height: tex_h as u32,
        layers: morph_target_count as u32,
        data,
    })
}

fn write_morph_channel<I>(layer_slice: &mut [f32], iter: I, texel_offset: usize)
where
    I: Iterator<Item = [f32; 3]>,
{
    for (v_i, delta) in iter.enumerate() {
        let off = (v_i * 2 + texel_offset) * 4;
        layer_slice[off] = delta[0];
        layer_slice[off + 1] = delta[1];
        layer_slice[off + 2] = delta[2];
    }
}

fn compute_avatar_framing(
    nodes: &[VrmNodeDef],
    humanoid: &HumanoidBoneTable,
    max_vertex_y: f32,
) -> AvatarFramingMetrics {
    let head_pos = humanoid
        .head
        .and_then(|n| nodes.get(n))
        .map(|n| n.rest_world_matrix.transform_point3(Vec3::ZERO))
        .unwrap_or(Vec3::new(0.0, 1.42, 0.0));

    let chest_y = humanoid
        .upper_chest
        .or(humanoid.chest)
        .or(humanoid.spine)
        .and_then(|n| nodes.get(n))
        .map(|n| n.rest_world_matrix.transform_point3(Vec3::ZERO).y)
        .unwrap_or(head_pos.y - 0.24);

    let crown_y = if max_vertex_y.is_finite() && max_vertex_y > head_pos.y + 0.05 {
        max_vertex_y.min(head_pos.y + 0.42)
    } else {
        head_pos.y + 0.24
    };

    // Center slightly above the head pivot (near eye/nose bridge level)
    let eye_level_y = humanoid
        .left_eye
        .and_then(|n| nodes.get(n))
        .map(|n| n.rest_world_matrix.transform_point3(Vec3::ZERO).y)
        .unwrap_or(head_pos.y + 0.075);

    AvatarFramingMetrics {
        head_center: Vec3::new(head_pos.x, eye_level_y, head_pos.z),
        crown_y,
        bust_bottom_y: chest_y.min(head_pos.y - 0.16),
    }
}

/// Computes camera view and projection matrices for framing the VRM avatar bust.
pub fn compute_bust_camera_matrices(
    framing: &AvatarFramingMetrics,
    camera: BustCameraParams,
) -> (Mat4, Mat4, Vec3) {
    let fov_y = 24.0f32.to_radians();
    let half_tan = (0.5 * fov_y).tan();

    let vertical_span = (framing.crown_y + 0.04 - framing.bust_bottom_y).clamp(0.28, 1.10);
    // Keep horizontal shoulders framed nicely on narrow portrait aspect ratios too
    let aspect_comp = if camera.aspect < 0.9 {
        (0.9 / camera.aspect.max(0.25)).min(1.65)
    } else {
        1.0
    };
    let base_dist = (0.52 * vertical_span / half_tan) * aspect_comp;
    let dist = (base_dist / camera.zoom.clamp(0.35, 3.5)).clamp(0.25, 6.0);

    let target_y = 0.52 * framing.head_center.y
        + 0.48 * (0.5 * (framing.crown_y + framing.bust_bottom_y))
        + camera.offset_y * vertical_span;
    let target = Vec3::new(framing.head_center.x, target_y, framing.head_center.z);
    let cam_pos = target + Vec3::new(0.0, 0.015, dist);

    let view = Mat4::look_at_rh(cam_pos, target, Vec3::Y);
    let proj = Mat4::perspective_rh_gl(fov_y, camera.aspect.max(0.1), 0.05, 25.0);
    (view, proj, cam_pos)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Synthesizes a minimal valid binary `.glb` VRM 1.0 avatar in memory for unit & GPU testing.
    pub fn build_minimal_test_vrm1_glb() -> Vec<u8> {
        // 3 vertices (1 triangle in `head` local space, where `head` world Y = 1.40) + 1 morph delta
        let positions: [[f32; 3]; 3] = [[-0.12, -0.05, 0.0], [0.12, -0.05, 0.0], [0.0, 0.20, 0.0]];
        let normals: [[f32; 3]; 3] = [[0.0, 0.0, 1.0]; 3];
        let uvs: [[f32; 2]; 3] = [[0.0, 1.0], [1.0, 1.0], [0.5, 0.0]];
        let indices: [u16; 3] = [0, 1, 2];
        let morph_pos: [[f32; 3]; 3] = [[0.0, -0.04, 0.0], [0.0, -0.04, 0.0], [0.0, 0.02, 0.0]];

        let mut bin = Vec::new();
        let pos_off = bin.len();
        bin.extend_from_slice(bytemuck::cast_slice(&positions));
        let norm_off = bin.len();
        bin.extend_from_slice(bytemuck::cast_slice(&normals));
        let uv_off = bin.len();
        bin.extend_from_slice(bytemuck::cast_slice(&uvs));
        let idx_off = bin.len();
        bin.extend_from_slice(bytemuck::cast_slice(&indices));
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let mpos_off = bin.len();
        bin.extend_from_slice(bytemuck::cast_slice(&morph_pos));
        let total_bin = bin.len();

        let json = serde_json::json!({
            "asset": { "version": "2.0" },
            "extensionsUsed": ["VRMC_vrm", "VRMC_materials_mtoon"],
            "extensions": {
                "VRMC_vrm": {
                    "specVersion": "1.0",
                    "meta": { "name": "TestChibi", "authors": ["Test"] },
                    "humanoid": {
                        "humanBones": {
                            "hips": { "node": 0 },
                            "head": { "node": 1 }
                        }
                    },
                    "expressions": {
                        "preset": {
                            "aa": {
                                "morphTargetBinds": [{ "node": 1, "index": 0, "weight": 1.0 }]
                            }
                        }
                    }
                }
            },
            "scenes": [{ "nodes": [0] }],
            "scene": 0,
            "nodes": [
                { "name": "hips", "translation": [0.0, 0.9, 0.0], "children": [1] },
                { "name": "head", "translation": [0.0, 0.5, 0.0], "mesh": 0 }
            ],
            "materials": [{
                "name": "FaceMToon",
                "pbrMetallicRoughness": {
                    "baseColorFactor": [0.95, 0.55, 0.65, 1.0]
                },
                "extensions": {
                    "VRMC_materials_mtoon": {
                        "specVersion": "1.0",
                        "shadeColorFactor": [0.75, 0.35, 0.45],
                        "shadingToonyFactor": 0.92,
                        "outlineWidthMode": "worldCoordinates",
                        "outlineWidthFactor": 0.002,
                        "outlineColorFactor": [0.15, 0.08, 0.12]
                    }
                }
            }],
            "meshes": [{
                "name": "HeadMesh",
                "primitives": [{
                    "attributes": { "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2 },
                    "indices": 3,
                    "material": 0,
                    "targets": [{ "POSITION": 4 }]
                }]
            }],
            "buffers": [{ "byteLength": total_bin }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": pos_off, "byteLength": 36 },
                { "buffer": 0, "byteOffset": norm_off, "byteLength": 36 },
                { "buffer": 0, "byteOffset": uv_off, "byteLength": 24 },
                { "buffer": 0, "byteOffset": idx_off, "byteLength": 6 },
                { "buffer": 0, "byteOffset": mpos_off, "byteLength": 36 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [-0.12, -0.05, 0.0], "max": [0.12, 0.20, 0.0] },
                { "bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3" },
                { "bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2" },
                { "bufferView": 3, "componentType": 5123, "count": 3, "type": "SCALAR" },
                { "bufferView": 4, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0.0, -0.04, 0.0], "max": [0.0, 0.02, 0.0] }
            ]
        });

        let mut json_bytes = serde_json::to_vec(&json).unwrap();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }

        let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total_len);
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total_len as u32).to_le_bytes());

        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // JSON
        glb.extend_from_slice(&json_bytes);

        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x004E4942u32.to_le_bytes()); // BIN\0
        glb.extend_from_slice(&bin);
        glb
    }

    #[test]
    fn test_load_minimal_vrm1_glb_parses_bones_mtoon_and_morphs() {
        let glb = build_minimal_test_vrm1_glb();
        let asset = load_vrm_from_bytes(&glb).expect("must load synthetic VRM 1.0");
        assert_eq!(asset.title, "TestChibi");
        assert!(!asset.is_vrm0);
        assert_eq!(asset.humanoid.hips, Some(0));
        assert_eq!(asset.humanoid.head, Some(1));
        assert_eq!(asset.primitives.len(), 1);
        assert_eq!(asset.primitives[0].morph_target_count, 1);
        assert!(asset.primitives[0].morphs.is_some());
        assert_eq!(
            asset.preset_expressions[VrmPresetExpression::Aa as usize]
                .binds
                .len(),
            1
        );
        assert_eq!(asset.materials[0].outline_mode, OutlineModeKind::World);
    }
}
