use glam::{Mat4, Quat, Vec3};

#[derive(Clone, Copy, Debug)]
pub enum SpringColliderShape {
    Sphere {
        offset: Vec3,
        radius: f32,
    },
    Capsule {
        offset: Vec3,
        tail: Vec3,
        radius: f32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct SpringColliderDef {
    pub node_idx: usize,
    pub shape: SpringColliderShape,
}

#[derive(Clone, Copy, Debug)]
struct WorldCollider {
    p0: Vec3,
    p1: Vec3,
    radius: f32,
    is_capsule: bool,
}

#[derive(Clone, Debug)]
pub struct SpringJointLink {
    pub node_idx: usize,
    pub parent_node_idx: Option<usize>,
    pub local_rest_pos: Vec3,
    pub local_rest_rot: Quat,
    pub local_rest_scale: Vec3,
    pub local_bone_axis: Vec3,
    pub bone_length: f32,
    pub stiffness: f32,
    pub gravity_power: f32,
    pub gravity_dir: Vec3,
    pub drag_force: f32,
    pub hit_radius: f32,
    pub collider_indices: Vec<usize>,
}

#[derive(Clone, Copy, Debug)]
struct JointRuntimeState {
    prev_tail: Vec3,
    current_tail: Vec3,
}

pub struct SpringBoneWorld {
    pub colliders: Vec<SpringColliderDef>,
    pub links: Vec<SpringJointLink>,
    states: Vec<JointRuntimeState>,
    world_colliders_scratch: Vec<WorldCollider>,
    initialized: bool,
    accum_dt: f32,
}

impl SpringBoneWorld {
    pub fn new(colliders: Vec<SpringColliderDef>, links: Vec<SpringJointLink>) -> Self {
        let n = links.len();
        let c = colliders.len();
        Self {
            colliders,
            links,
            states: vec![
                JointRuntimeState {
                    prev_tail: Vec3::ZERO,
                    current_tail: Vec3::ZERO,
                };
                n
            ],
            world_colliders_scratch: Vec::with_capacity(c),
            initialized: false,
            accum_dt: 0.0,
        }
    }

    /// Steps Verlet secondary physics and updates `local_rotations` and `world_matrices` in-place.
    /// `root_transform` is the model root transform (e.g. `R_y(PI)` for VRM 0.x, identity for VRM 1.0).
    pub fn step(
        &mut self,
        dt: f32,
        root_transform: Mat4,
        local_rotations: &mut [Quat],
        world_matrices: &mut [Mat4],
    ) {
        if self.links.is_empty() {
            return;
        }
        if !self.initialized {
            self.init_tails(root_transform, world_matrices);
            return;
        }

        const FIXED_STEP: f32 = 1.0 / 90.0;
        self.accum_dt = (self.accum_dt + dt.clamp(0.0, 0.08)).min(FIXED_STEP * 4.0);
        let mut steps = 0;
        while self.accum_dt >= FIXED_STEP && steps < 4 {
            self.accum_dt -= FIXED_STEP;
            self.substep(FIXED_STEP, root_transform, local_rotations, world_matrices);
            steps += 1;
        }
        // If monitor runs faster than 90Hz and no substep fired this tick, still re-project rotations
        // from `current_tail` against the freshly animated parent bones so hair stays glued to the head.
        if steps == 0 {
            self.apply_current_tails(root_transform, local_rotations, world_matrices);
        }
    }

    fn init_tails(&mut self, root_transform: Mat4, world_matrices: &[Mat4]) {
        for (state, link) in self.states.iter_mut().zip(&self.links) {
            let node_world = world_matrices
                .get(link.node_idx)
                .copied()
                .unwrap_or(root_transform);
            let tail = node_world.transform_point3(link.local_bone_axis * link.bone_length);
            *state = JointRuntimeState {
                prev_tail: tail,
                current_tail: tail,
            };
        }
        self.initialized = true;
    }

    fn refresh_world_colliders(&mut self, world_matrices: &[Mat4]) {
        self.world_colliders_scratch.clear();
        self.world_colliders_scratch
            .extend(self.colliders.iter().map(|def| {
                let m = world_matrices
                    .get(def.node_idx)
                    .copied()
                    .unwrap_or(Mat4::IDENTITY);
                world_collider_from_def(def.shape, m)
            }));
    }

    fn substep(
        &mut self,
        dt: f32,
        root_transform: Mat4,
        local_rotations: &mut [Quat],
        world_matrices: &mut [Mat4],
    ) {
        self.refresh_world_colliders(world_matrices);
        let step_ctx = SubstepContext { dt, root_transform };
        for i in 0..self.links.len() {
            self.step_joint(i, step_ctx, local_rotations, world_matrices);
        }
    }

    fn step_joint(
        &mut self,
        joint_idx: usize,
        ctx: SubstepContext,
        local_rotations: &mut [Quat],
        world_matrices: &mut [Mat4],
    ) {
        let link = &self.links[joint_idx];
        let parent_world = resolve_parent_world(link, ctx.root_transform, world_matrices);
        let (_, parent_rot, _) = parent_world.to_scale_rotation_translation();
        let head_pos = parent_world.transform_point3(link.local_rest_pos);
        let rest_world_rot = parent_rot * link.local_rest_rot;

        let state = &mut self.states[joint_idx];
        reset_if_overstretched(state, link, head_pos, rest_world_rot);
        let frame = JointRestFrame {
            head_pos,
            rest_world_rot,
            dt: ctx.dt,
        };
        let integrated = integrate_joint_tail(state, link, frame);
        let next_tail =
            resolve_tail_collisions(&self.world_colliders_scratch, link, head_pos, integrated);
        state.prev_tail = state.current_tail;
        state.current_tail = next_tail;

        let target = JointProjection {
            parent_world,
            parent_rot,
            head_pos,
            rest_world_rot,
            tail_pos: next_tail,
        };
        apply_joint_projection(link, &target, local_rotations, world_matrices);
    }

    fn apply_current_tails(
        &self,
        root_transform: Mat4,
        local_rotations: &mut [Quat],
        world_matrices: &mut [Mat4],
    ) {
        for (state, link) in self.states.iter().zip(&self.links) {
            let parent_world = resolve_parent_world(link, root_transform, world_matrices);
            let (_, parent_rot, _) = parent_world.to_scale_rotation_translation();
            let target = JointProjection {
                parent_world,
                parent_rot,
                head_pos: parent_world.transform_point3(link.local_rest_pos),
                rest_world_rot: parent_rot * link.local_rest_rot,
                tail_pos: state.current_tail,
            };
            apply_joint_projection(link, &target, local_rotations, world_matrices);
        }
    }
}

#[derive(Clone, Copy)]
struct SubstepContext {
    dt: f32,
    root_transform: Mat4,
}

#[derive(Clone, Copy)]
struct JointRestFrame {
    head_pos: Vec3,
    rest_world_rot: Quat,
    dt: f32,
}

struct JointProjection {
    parent_world: Mat4,
    parent_rot: Quat,
    head_pos: Vec3,
    rest_world_rot: Quat,
    tail_pos: Vec3,
}

fn world_collider_from_def(shape: SpringColliderShape, m: Mat4) -> WorldCollider {
    match shape {
        SpringColliderShape::Sphere { offset, radius } => {
            let p0 = m.transform_point3(offset);
            WorldCollider {
                p0,
                p1: p0,
                radius,
                is_capsule: false,
            }
        }
        SpringColliderShape::Capsule {
            offset,
            tail,
            radius,
        } => WorldCollider {
            p0: m.transform_point3(offset),
            p1: m.transform_point3(tail),
            radius,
            is_capsule: true,
        },
    }
}

fn resolve_parent_world(
    link: &SpringJointLink,
    root_transform: Mat4,
    world_matrices: &[Mat4],
) -> Mat4 {
    link.parent_node_idx
        .and_then(|p| world_matrices.get(p).copied())
        .unwrap_or(root_transform)
}

fn reset_if_overstretched(
    state: &mut JointRuntimeState,
    link: &SpringJointLink,
    head_pos: Vec3,
    rest_world_rot: Quat,
) {
    let max_stretch = (link.bone_length * 3.5).max(0.25);
    if (state.current_tail - head_pos).length_squared() > max_stretch * max_stretch {
        let reset_tail = head_pos + (rest_world_rot * link.local_bone_axis) * link.bone_length;
        state.current_tail = reset_tail;
        state.prev_tail = reset_tail;
    }
}

fn integrate_joint_tail(
    state: &JointRuntimeState,
    link: &SpringJointLink,
    frame: JointRestFrame,
) -> Vec3 {
    let inertia = (state.current_tail - state.prev_tail) * (1.0 - link.drag_force.clamp(0.0, 1.0));
    let stiffness_vec = (frame.rest_world_rot * link.local_bone_axis) * (link.stiffness * frame.dt);
    let gravity_vec = link.gravity_dir * (link.gravity_power * frame.dt);
    let candidate = state.current_tail + inertia + stiffness_vec + gravity_vec;
    let dir = (candidate - frame.head_pos).normalize_or_zero();
    if dir.length_squared() > 1e-8 {
        frame.head_pos + dir * link.bone_length
    } else {
        frame.head_pos + (frame.rest_world_rot * link.local_bone_axis) * link.bone_length
    }
}

fn resolve_tail_collisions(
    colliders: &[WorldCollider],
    link: &SpringJointLink,
    head_pos: Vec3,
    initial_tail: Vec3,
) -> Vec3 {
    link.collider_indices
        .iter()
        .filter_map(|&idx| colliders.get(idx))
        .fold(initial_tail, |tail, col| {
            push_tail_out_of_collider(tail, col, link, head_pos)
        })
}

fn push_tail_out_of_collider(
    tail: Vec3,
    col: &WorldCollider,
    link: &SpringJointLink,
    head_pos: Vec3,
) -> Vec3 {
    let closest = if col.is_capsule {
        closest_point_on_segment(col.p0, col.p1, tail)
    } else {
        col.p0
    };
    let r_sum = link.hit_radius + col.radius;
    let diff = tail - closest;
    let dist_sq = diff.length_squared();
    if dist_sq >= r_sum * r_sum {
        return tail;
    }
    let push_dir = if dist_sq > 1e-10 {
        diff / dist_sq.sqrt()
    } else {
        Vec3::Z
    };
    let pushed = closest + push_dir * r_sum;
    let clamped_dir = (pushed - head_pos).normalize_or_zero();
    if clamped_dir.length_squared() > 1e-8 {
        head_pos + clamped_dir * link.bone_length
    } else {
        pushed
    }
}

fn apply_joint_projection(
    link: &SpringJointLink,
    target: &JointProjection,
    local_rotations: &mut [Quat],
    world_matrices: &mut [Mat4],
) {
    let new_dir = (target.tail_pos - target.head_pos).normalize_or_zero();
    let rest_dir = (target.rest_world_rot * link.local_bone_axis).normalize_or_zero();
    if new_dir.length_squared() <= 1e-8 || rest_dir.length_squared() <= 1e-8 {
        return;
    }
    let delta_world = Quat::from_rotation_arc(rest_dir, new_dir);
    let new_local_rot =
        (target.parent_rot.inverse() * delta_world * target.rest_world_rot).normalize();
    if let Some(slot) = local_rotations.get_mut(link.node_idx) {
        *slot = new_local_rot;
    }
    if let Some(wm) = world_matrices.get_mut(link.node_idx) {
        *wm = target.parent_world
            * Mat4::from_scale_rotation_translation(
                link.local_rest_scale,
                new_local_rot,
                link.local_rest_pos,
            );
    }
}

fn closest_point_on_segment(a: Vec3, b: Vec3, p: Vec3) -> Vec3 {
    let ab = b - a;
    let len_sq = ab.length_squared();
    if len_sq <= 1e-10 {
        return a;
    }
    let t = ((p - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    a + ab * t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_springbone_preserves_length_and_pushes_out_of_sphere_collider() {
        let colliders = vec![SpringColliderDef {
            node_idx: 0,
            shape: SpringColliderShape::Sphere {
                offset: Vec3::new(0.0, -0.10, 0.0),
                radius: 0.05,
            },
        }];
        let links = vec![SpringJointLink {
            node_idx: 1,
            parent_node_idx: Some(0),
            local_rest_pos: Vec3::ZERO,
            local_rest_rot: Quat::IDENTITY,
            local_rest_scale: Vec3::ONE,
            local_bone_axis: Vec3::NEG_Y,
            bone_length: 0.10,
            stiffness: 0.5,
            gravity_power: 0.2,
            gravity_dir: Vec3::NEG_Y,
            drag_force: 0.4,
            hit_radius: 0.02,
            collider_indices: vec![0],
        }];

        let mut world = SpringBoneWorld::new(colliders, links);
        let mut local_rots = vec![Quat::IDENTITY, Quat::IDENTITY];
        let mut world_mats = vec![Mat4::IDENTITY, Mat4::IDENTITY];

        // Frame 0 initializes tail
        world.step(1.0 / 60.0, Mat4::IDENTITY, &mut local_rots, &mut world_mats);
        // Step several frames; sphere at (0, -0.10, 0) must push tail away while keeping length = 0.10
        for _ in 0..10 {
            world.step(1.0 / 60.0, Mat4::IDENTITY, &mut local_rots, &mut world_mats);
        }

        let tail = world.states[0].current_tail;
        assert!((tail.length() - 0.10).abs() < 1e-4);
        let dist_to_sphere = (tail - Vec3::new(0.0, -0.10, 0.0)).length();
        assert!(
            dist_to_sphere >= 0.069,
            "tail must be pushed outside collider + hit_radius"
        );
    }
}
