//! Official `rapier3d-f64` (Apache-2.0) 6-DOF rigid-body, voxel, compound, and CCD physics step.

use std::collections::HashSet;

use rapier3d_f64::glamx::{DPose3, DRot3, DVec3, I64Vec3};
use rapier3d_f64::prelude::*;

use crate::aero::{self, PilotInput};
use crate::body::{RigidContraption, StepTelemetry};
use crate::buoyancy;
use crate::math::{
    GRAVITY, Pos, Vec3, quat_normalize, quat_rotate, quat_rotate_inv, quat_to_yaw_pitch_roll,
    v_add, v_len, v_scale, v_sub,
};
use crate::wheels;

const MAX_LINEAR_SPEED: f64 = 45.0;
const MAX_ANGULAR_SPEED: f64 = 4.0;
const LINEAR_SLOP: f64 = 1e-7;

fn to_dvec(v: Vec3) -> DVec3 {
    DVec3::new(v[0], v[1], v[2])
}

fn from_dvec(v: DVec3) -> Vec3 {
    [v.x, v.y, v.z]
}

fn to_drot(q: [f64; 4]) -> DRot3 {
    let q = quat_normalize(q);
    DRot3::from_xyzw(q[1], q[2], q[3], q[0]).normalize()
}

fn from_drot(q: DRot3) -> [f64; 4] {
    quat_normalize([q.w, q.x, q.y, q.z])
}

fn clamp_vec(v: Vec3, max_len: f64) -> Vec3 {
    let l = v_len(v);
    if l > max_len && l.is_finite() {
        v_scale(v, max_len / l)
    } else if v.iter().all(|x| x.is_finite()) {
        v
    } else {
        [0.0; 3]
    }
}

fn greedy_merge_full_blocks(coords: &[[i32; 3]]) -> Vec<[i32; 6]> {
    let mut sorted = coords.to_vec();
    sorted.sort_unstable();
    let mut remaining: HashSet<[i32; 3]> = sorted.iter().copied().collect();
    let mut boxes = Vec::new();
    for start in sorted {
        if !remaining.contains(&start) {
            continue;
        }
        let [x0, y0, z0] = start;
        let mut x1 = x0 + 1;
        while remaining.contains(&[x1, y0, z0]) {
            x1 += 1;
        }
        let mut z1 = z0 + 1;
        'z_loop: loop {
            for x in x0..x1 {
                if !remaining.contains(&[x, y0, z1]) {
                    break 'z_loop;
                }
            }
            z1 += 1;
        }
        let mut y1 = y0 + 1;
        'y_loop: loop {
            for x in x0..x1 {
                for z in z0..z1 {
                    if !remaining.contains(&[x, y1, z]) {
                        break 'y_loop;
                    }
                }
            }
            y1 += 1;
        }
        for x in x0..x1 {
            for y in y0..y1 {
                for z in z0..z1 {
                    remaining.remove(&[x, y, z]);
                }
            }
        }
        boxes.push([x0, y0, z0, x1, y1, z1]);
    }
    boxes
}

fn build_vessel_colliders(body: &RigidContraption) -> Vec<(DVec3, SharedShape)> {
    let com = to_dvec(body.mass.center_of_mass);
    let mut full_coords = Vec::new();
    let mut shapes: Vec<(DPose3, SharedShape)> = Vec::new();

    for cell in &body.blocks {
        match &cell.shape {
            None => full_coords.push(cell.local),
            Some(boxes) => {
                for b in boxes {
                    let hx = f64::from(b[3] - b[0]) * 0.5;
                    let hy = f64::from(b[4] - b[1]) * 0.5;
                    let hz = f64::from(b[5] - b[2]) * 0.5;
                    if hx <= 1e-6 || hy <= 1e-6 || hz <= 1e-6 {
                        continue;
                    }
                    let cx = f64::from(cell.local[0]) + f64::from(b[0] + b[3]) * 0.5 - com.x;
                    let cy = f64::from(cell.local[1]) + f64::from(b[1] + b[4]) * 0.5 - com.y;
                    let cz = f64::from(cell.local[2]) + f64::from(b[2] + b[5]) * 0.5 - com.z;
                    shapes.push((
                        DPose3::from_translation(DVec3::new(cx, cy, cz)),
                        SharedShape::cuboid(hx, hy, hz),
                    ));
                }
            }
        }
    }

    for [x0, y0, z0, x1, y1, z1] in greedy_merge_full_blocks(&full_coords) {
        let hx = f64::from(x1 - x0) * 0.5;
        let hy = f64::from(y1 - y0) * 0.5;
        let hz = f64::from(z1 - z0) * 0.5;
        let cx = f64::from(x0 + x1) * 0.5 - com.x;
        let cy = f64::from(y0 + y1) * 0.5 - com.y;
        let cz = f64::from(z0 + z1) * 0.5 - com.z;
        shapes.push((
            DPose3::from_translation(DVec3::new(cx, cy, cz)),
            SharedShape::cuboid(hx, hy, hz),
        ));
    }

    shapes
        .into_iter()
        .map(|(pose, shape)| (pose.translation, shape))
        .collect()
}

fn build_terrain_colliders<S: AsRef<[[f64; 6]]>>(
    bodies: &[&mut RigidContraption],
    dt: f64,
    shapes: &impl Fn(Pos) -> S,
) -> (Vec<I64Vec3>, Vec<(DPose3, SharedShape)>) {
    let mut visited = HashSet::new();
    let mut voxels = Vec::new();
    let mut custom = Vec::new();

    for body in bodies {
        let lo = body.mass.bounds_min;
        let hi = body.mass.bounds_max;
        let center = body.local_to_world(v_scale(v_add(lo, hi), 0.5));
        let half = v_scale(v_sub(hi, lo), 0.5);
        let axes = [
            quat_rotate(body.orientation, [1.0, 0.0, 0.0]),
            quat_rotate(body.orientation, [0.0, 1.0, 0.0]),
            quat_rotate(body.orientation, [0.0, 0.0, 1.0]),
        ];
        let mut ext = [0, 1, 2].map(|i| (0..3).map(|j| axes[j][i].abs() * half[j]).sum::<f64>());
        let margin = (v_len(body.velocity) + v_len(half) * v_len(body.angular_velocity)) * dt + 2.0;
        for i in 0..3 {
            ext[i] += margin.min(64.0);
        }

        let x0 = (center[0] - ext[0]).floor() as i32;
        let x1 = (center[0] + ext[0]).ceil() as i32;
        let y0 = ((center[1] - ext[1]).floor() as i32).saturating_sub(1);
        let y1 = (center[1] + ext[1]).ceil() as i32;
        let z0 = (center[2] - ext[2]).floor() as i32;
        let z1 = (center[2] + ext[2]).ceil() as i32;

        for x in x0..=x1 {
            for y in y0..=y1 {
                for z in z0..=z1 {
                    let pos = [x, y, z];
                    if !visited.insert(pos) {
                        continue;
                    }
                    let boxes = shapes(pos);
                    let slice = boxes.as_ref();
                    if slice.is_empty() {
                        continue;
                    }
                    if slice == [[0.0, 0.0, 0.0, 1.0, 1.0, 1.0]] {
                        voxels.push(I64Vec3::new(i64::from(x), i64::from(y), i64::from(z)));
                    } else {
                        for b in slice {
                            let hx = (b[3] - b[0]) * 0.5;
                            let hy = (b[4] - b[1]) * 0.5;
                            let hz = (b[5] - b[2]) * 0.5;
                            if hx <= 1e-6 || hy <= 1e-6 || hz <= 1e-6 {
                                continue;
                            }
                            let cx = f64::from(x) + (b[0] + b[3]) * 0.5;
                            let cy = f64::from(y) + (b[1] + b[4]) * 0.5;
                            let cz = f64::from(z) + (b[2] + b[5]) * 0.5;
                            custom.push((
                                DPose3::from_translation(DVec3::new(cx, cy, cz)),
                                SharedShape::cuboid(hx, hy, hz),
                            ));
                        }
                    }
                }
            }
        }
    }

    (voxels, custom)
}

/// Reusable Rapier3D-f64 simulation pipeline & constraint sets (kept ready for Stage 3/4 joints).
pub struct RapierScene {
    pub pipeline: PhysicsPipeline,
    pub islands: IslandManager,
    pub broad_phase: BroadPhaseBvh,
    pub narrow_phase: NarrowPhase,
    pub impulse_joints: ImpulseJointSet,
    pub multibody_joints: MultibodyJointSet,
    pub soft_bodies: SoftBodySet,
    pub ccd_solver: CCDSolver,
}

impl Default for RapierScene {
    fn default() -> Self {
        Self {
            pipeline: PhysicsPipeline::new(),
            islands: IslandManager::new(),
            broad_phase: BroadPhaseBvh::new(),
            narrow_phase: NarrowPhase::new(),
            impulse_joints: ImpulseJointSet::new(),
            multibody_joints: MultibodyJointSet::new(),
            soft_bodies: SoftBodySet::new(),
            ccd_solver: CCDSolver::new(),
        }
    }
}

/// Steps one or more vessels simultaneously through official `rapier3d-f64` with native voxel colliders and CCD.
pub fn step_vessels<S: AsRef<[[f64; 6]]>>(
    bodies: &mut [&mut RigidContraption],
    inputs: &[PilotInput],
    dt: f64,
    shapes: &impl Fn(Pos) -> S,
) -> Vec<StepTelemetry> {
    let dt = dt.clamp(0.001, 0.1);
    if bodies.is_empty() {
        return Vec::new();
    }

    let mut scene = RapierScene::default();
    let params = IntegrationParameters {
        dt,
        min_ccd_dt: dt / 32.0,
        normalized_allowed_linear_error: LINEAR_SLOP,
        normalized_max_corrective_velocity: 3.0,
        normalized_prediction_distance: 0.03,
        contact_softness: SpringCoefficients::new(200.0, 10.0),
        static_contact_softness: SpringCoefficients::new(600.0, 10.0),
        num_solver_iterations: 16,
        num_internal_pgs_iterations: 4,
        num_internal_stabilization_iterations: 1,
        max_ccd_substeps: 4,
        contact_recycling: false,
        friction_in_bias_pass: false,
        friction_model: FrictionModel::Coulomb,
        ..IntegrationParameters::default()
    };

    let mut rb_set = RigidBodySet::new();
    let mut col_set = ColliderSet::new();

    let (terrain_voxels, terrain_custom) = build_terrain_colliders(bodies, dt, shapes);
    if !terrain_voxels.is_empty() {
        col_set.insert(
            ColliderBuilder::new(SharedShape::voxels(DVec3::ONE, &terrain_voxels))
                .friction(0.5)
                .restitution(0.0)
                .build(),
        );
    }
    if !terrain_custom.is_empty() {
        col_set.insert(
            ColliderBuilder::new(SharedShape::compound(terrain_custom))
                .friction(0.5)
                .restitution(0.0)
                .build(),
        );
    }

    struct BodyMeta {
        rb_handle: RigidBodyHandle,
        colliders: Vec<ColliderHandle>,
        weight_n: f64,
        lift_n: f64,
        grounded_wheels: usize,
        throttle: f32,
        engine_rpm: f32,
    }

    let mut metas = Vec::with_capacity(bodies.len());
    for (idx, body) in bodies.iter_mut().enumerate() {
        let input = inputs.get(idx).copied().unwrap_or_default().clamped();
        body.throttle = input.throttle;

        let cm_world = v_add(body.position, body.mass.center_of_mass);
        let weight_n = body.mass.total_mass * GRAVITY;
        let gravity_force = [0.0, -weight_n, 0.0];

        let buoy = buoyancy::solve_buoyancy(
            cm_world[1],
            body.orientation,
            body.mass.center_of_mass,
            &body.blocks,
            &body.balloons,
            (body.burner_heat > 0).then_some(body.burner_heat),
            input.vertical,
        );

        let aero = aero::step_aero(
            cm_world[1],
            body.velocity,
            body.orientation,
            body.angular_velocity,
            &body.mass,
            &body.blocks,
            input,
        );

        let wheel_res = wheels::step_with_raycast(
            body.position,
            body.velocity,
            body.orientation,
            body.angular_velocity,
            &body.mass,
            &body.blocks,
            input,
            dt,
            &body.wheel_visuals,
            |origin, down, length| wheels::raycast_shapes(origin, down, length, shapes),
        );
        body.wheel_visuals = wheel_res.wheel_states;

        let total_force = v_add(
            v_add(gravity_force, buoy.force_world),
            v_add(aero.force_world, wheel_res.force_world),
        );
        let total_torque_local =
            v_add(buoy.torque_local, v_add(aero.torque_local, wheel_res.torque_local));
        let total_torque_world = quat_rotate(body.orientation, total_torque_local);

        let init_vel = clamp_vec(body.velocity, MAX_LINEAR_SPEED);
        let init_angvel_world =
            quat_rotate(body.orientation, clamp_vec(body.angular_velocity, MAX_ANGULAR_SPEED));

        let mprops = MassProperties::new(
            DVec3::ZERO,
            body.mass.total_mass.max(1e-6),
            DVec3::new(
                body.mass.inertia_diag[0].max(1e-6),
                body.mass.inertia_diag[1].max(1e-6),
                body.mass.inertia_diag[2].max(1e-6),
            ),
        );

        let rb = RigidBodyBuilder::dynamic()
            .pose(DPose3::from_parts(to_dvec(cm_world), to_drot(body.orientation)))
            .linvel(to_dvec(init_vel))
            .angvel(to_dvec(init_angvel_world))
            .additional_mass_properties(mprops)
            .ccd_enabled(true)
            .can_sleep(false)
            .build();
        let rb_handle = rb_set.insert(rb);
        if let Some(rb_mut) = rb_set.get_mut(rb_handle) {
            rb_mut.add_force(to_dvec(total_force), false);
            rb_mut.add_torque(to_dvec(total_torque_world), false);
        }

        let mut colliders = Vec::new();
        for (offset, shape) in build_vessel_colliders(body) {
            let col = ColliderBuilder::new(shape)
                .translation(offset)
                .density(0.0)
                .friction(0.5)
                .restitution(0.0)
                .contact_skin(0.0)
                .build();
            colliders.push(col_set.insert_with_parent(col, rb_handle, &mut rb_set));
        }

        let engine_count = body
            .blocks
            .iter()
            .filter(|b| crate::catalog::is_engine(&b.id))
            .count();
        let engine_rpm = aero::compute_propeller_rpm(engine_count, 48.0, input.throttle);
        let visual_rpm = if engine_rpm.abs() < 4.0 && input.throttle.abs() > 0.02 {
            input.throttle * 32.0
        } else {
            engine_rpm
        };
        body.propeller_angle = (body.propeller_angle
            + visual_rpm * (std::f32::consts::TAU / 60.0) * dt as f32)
            .rem_euclid(std::f32::consts::TAU);

        metas.push(BodyMeta {
            rb_handle,
            colliders,
            weight_n,
            lift_n: buoy.hot_air_lift_n + buoy.levitite_lift_n + aero.wing_lift_n,
            grounded_wheels: wheel_res.grounded_wheels,
            throttle: input.throttle,
            engine_rpm,
        });
    }

    scene.pipeline.step(
        DVec3::ZERO,
        &params,
        &mut scene.islands,
        &mut scene.broad_phase,
        &mut scene.narrow_phase,
        &mut rb_set,
        &mut col_set,
        &mut scene.impulse_joints,
        &mut scene.multibody_joints,
        &mut scene.soft_bodies,
        &mut scene.ccd_solver,
        &(),
        &(),
    );

    let detect_params = IntegrationParameters { dt: 0.0, ..params };
    scene.pipeline.step(
        DVec3::ZERO,
        &detect_params,
        &mut scene.islands,
        &mut scene.broad_phase,
        &mut scene.narrow_phase,
        &mut rb_set,
        &mut col_set,
        &mut scene.impulse_joints,
        &mut scene.multibody_joints,
        &mut scene.soft_bodies,
        &mut scene.ccd_solver,
        &(),
        &(),
    );

    let mut telemetry = Vec::with_capacity(bodies.len());
    for (body, meta) in bodies.iter_mut().zip(metas) {
        if let Some(rb) = rb_set.get(meta.rb_handle) {
            let ori = from_drot(*rb.rotation());
            let cm_world = from_dvec(rb.translation());
            body.position = v_sub(cm_world, body.mass.center_of_mass);
            body.orientation = ori;
            body.velocity = clamp_vec(from_dvec(rb.linvel()), MAX_LINEAR_SPEED);
            body.angular_velocity =
                clamp_vec(quat_rotate_inv(ori, from_dvec(rb.angvel())), MAX_ANGULAR_SPEED);
        }

        let mut hull_grounded = false;
        let mut pos_push = [0.0; 3];
        let mut neg_push = [0.0; 3];
        for &ch in &meta.colliders {
            for pair in scene.narrow_phase.contact_pairs_with(ch) {
                let other = if pair.collider1 == ch {
                    pair.collider2
                } else {
                    pair.collider1
                };
                let is_static = col_set.get(other).and_then(|c| c.parent()).is_none();
                for m in pair.manifolds() {
                    let n_vec = if pair.collider1 == ch {
                        -m.data.normal
                    } else {
                        m.data.normal
                    };
                    let n = [n_vec.x, n_vec.y, n_vec.z];
                    if n[1] > 0.5 && m.points.iter().any(|p| p.dist <= 0.02) {
                        hull_grounded = true;
                    }
                    if is_static && n[1] <= 0.5 && !m.points.is_empty() {
                        let min_dist = m.points.iter().map(|p| p.dist).fold(f64::INFINITY, f64::min);
                        if min_dist < 0.0 {
                            let depth = -min_dist;
                            for i in 0..3 {
                                let p = n[i] * depth;
                                if p > 0.0 {
                                    pos_push[i] = pos_push[i].max(p);
                                } else if p < 0.0 {
                                    neg_push[i] = neg_push[i].min(p);
                                }
                            }
                        }
                        if min_dist <= 1e-4 {
                            let vn = body.velocity[0] * n[0]
                                + body.velocity[1] * n[1]
                                + body.velocity[2] * n[2];
                            if vn < -0.5 {
                                body.velocity = v_sub(body.velocity, v_scale(n, vn));
                            }
                        }
                    }
                }
            }
        }
        body.position = v_add(body.position, v_add(pos_push, neg_push));

        body.grounded = hull_grounded || meta.grounded_wheels > 0;
        body.engine_rpm = meta.engine_rpm;
        let (yaw_deg, pitch_deg, roll_deg) = quat_to_yaw_pitch_roll(body.orientation);
        telemetry.push(StepTelemetry {
            altitude: body.position[1] + body.mass.center_of_mass[1],
            speed_mps: v_len(body.velocity),
            vertical_speed: body.velocity[1],
            lift_ratio: meta.lift_n / meta.weight_n.max(1.0),
            throttle: meta.throttle,
            yaw_deg,
            pitch_deg,
            roll_deg,
            grounded: body.grounded,
        });
    }

    telemetry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Facing;
    use crate::mass::BlockCell;

    #[test]
    fn rapier_voxel_hull_slides_smoothly_across_flat_block_seams() {
        let mut hull = RigidContraption::from_blocks(
            1,
            [0.0, 64.0, 0.0],
            vec![
                BlockCell::new([0, 0, 0], "minecraft:iron_block", Facing::North),
                BlockCell::new([1, 0, 0], "minecraft:iron_block", Facing::North),
                BlockCell::new([0, 0, 1], "minecraft:iron_block", Facing::North),
                BlockCell::new([1, 0, 1], "minecraft:iron_block", Facing::North),
            ],
        );
        hull.velocity = [12.0, 0.0, 0.0];
        let floor = |p: Pos| -> &[[f64; 6]] {
            if p[1] == 63 { &[[0.0, 0.0, 0.0, 1.0, 1.0, 1.0]] } else { &[] }
        };
        for _ in 0..25 {
            step_vessels(&mut [&mut hull], &[PilotInput::default()], 0.05, &floor);
        }
        assert!(hull.position[0] > 5.0, "slid across multiple voxel seams: x={}", hull.position[0]);
        let (_, pitch, roll) = quat_to_yaw_pitch_roll(hull.orientation);
        assert!(pitch.abs() < 1.0 && roll.abs() < 1.0, "snagged on seam: pitch={pitch} roll={roll}");
    }

    #[test]
    fn rapier_ccd_stops_45_bps_hull_at_thin_wall() {
        let mut hull = RigidContraption::from_blocks(
            2,
            [0.0, 70.0, 0.0],
            vec![BlockCell::new([0, 0, 0], "minecraft:stone", Facing::North)],
        );
        hull.velocity = [45.0, 0.0, 0.0];
        let wall = |p: Pos| -> &[[f64; 6]] {
            if p[0] == 3 { &[[0.0, 0.0, 0.0, 1.0, 1.0, 1.0]] } else { &[] }
        };
        for _ in 0..10 {
            step_vessels(&mut [&mut hull], &[PilotInput::default()], 0.05, &wall);
            for cx in [0.0, 1.0] {
                for cy in [0.0, 1.0] {
                    for cz in [0.0, 1.0] {
                        let pt = hull.local_to_world([cx, cy, cz]);
                        assert!(pt[0] <= 3.01, "tunneled at 45 b/s: {pt:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn rapier_two_vessels_stack_and_transfer_momentum() {
        let mut floor_blocks = Vec::new();
        for x in -2..=2 {
            for z in -2..=2 {
                floor_blocks.push(BlockCell::new([x, 0, z], "minecraft:iron_block", Facing::North));
            }
        }
        let mut carrier = RigidContraption::from_blocks(1, [0.0, 64.0, 0.0], floor_blocks);
        let mut craft_blocks = Vec::new();
        for x in -1..=1 {
            for z in -1..=1 {
                craft_blocks.push(BlockCell::new([x, 0, z], "minecraft:oak_planks", Facing::North));
            }
        }
        let mut craft = RigidContraption::from_blocks(2, [0.0, 65.1, 0.0], craft_blocks);
        let ground = |p: Pos| -> &[[f64; 6]] {
            if p[1] <= 63 { &[[0.0, 0.0, 0.0, 1.0, 1.0, 1.0]] } else { &[] }
        };
        for _ in 0..40 {
            step_vessels(
                &mut [&mut carrier, &mut craft],
                &[PilotInput::default(), PilotInput::default()],
                0.05,
                &ground,
            );
        }
        assert!(carrier.grounded && craft.grounded);
        assert!((craft.position[1] - 65.0).abs() < 0.08, "y={}", craft.position[1]);
        let (_, pitch, roll) = quat_to_yaw_pitch_roll(craft.orientation);
        assert!(pitch.abs() < 0.5 && roll.abs() < 0.5, "pitch={pitch} roll={roll}");
    }

    #[test]
    fn parked_compound_chest_hull_stays_on_its_footprint() {
        let mut chest = BlockCell::new([1, 0, 0], "minecraft:chest", Facing::North);
        chest.shape = Some(vec![[0.0625, 0.0, 0.0625, 0.9375, 0.875, 0.9375]]);
        let mut hull = RigidContraption::from_blocks(
            3,
            [4.0, 80.0, 3.0],
            vec![
                BlockCell::new([0, 0, 0], "minecraft:oak_planks", Facing::North),
                chest,
                BlockCell::new([2, 0, 0], "minecraft:iron_block", Facing::North),
            ],
        );
        let floor = |p: Pos| -> &[[f64; 6]] {
            if p[1] <= 79 { &[[0.0, 0.0, 0.0, 1.0, 1.0, 1.0]] } else { &[] }
        };
        for tick in 0..200 {
            step_vessels(&mut [&mut hull], &[PilotInput::default()], 0.05, &floor);
            assert!(
                v_len(v_sub(hull.position, [4.0, 80.0, 3.0])) < 0.02,
                "tick={tick} drifted to {:?} (anchor {:?})",
                hull.position,
                hull.landing_anchor(0)
            );
        }
        assert_eq!(hull.landing_anchor(0), [4, 80, 3]);
    }
}
