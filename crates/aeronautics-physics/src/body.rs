//! 6-DOF rigid-body vessel state, step integration, terrain collision, and snapped disassembly.

use std::collections::HashSet;

use crate::aero::PilotInput;
use crate::buoyancy::{self, BalloonPocket};
use crate::mass::{self, BlockCell, MassProperties};
use crate::math::{
    IDENTITY_QUAT, Pos, Quat, Vec3, quat_rotate, quat_rotate_inv, quat_to_yaw_pitch_roll, v_add,
    v_sub,
};
use crate::wheels::WheelVisualState;

/// Live HUD/instrument readout returned after each physics step.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepTelemetry {
    pub altitude: f64,
    pub speed_mps: f64,
    pub vertical_speed: f64,
    pub lift_ratio: f64,
    pub throttle: f32,
    pub yaw_deg: f64,
    pub pitch_deg: f64,
    pub roll_deg: f64,
    pub grounded: bool,
}

/// A live assembled Create Aeronautics / Simulated / Offroad contraption.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RigidContraption {
    pub id: u64,
    /// World position of local `[0, 0, 0]` corner origin.
    pub position: Vec3,
    pub velocity: Vec3,
    pub orientation: Quat,
    pub angular_velocity: Vec3,
    pub throttle: f32,
    pub burner_heat: u8,
    pub engine_rpm: f32,
    pub blocks: Vec<BlockCell>,
    pub mass: MassProperties,
    pub balloons: Vec<BalloonPocket>,
    pub grounded: bool,
    /// Indices of outer/partial-shape blocks used for terrain & vessel contact tests.
    #[serde(skip)]
    pub surface_indices: Vec<usize>,
    /// Integrated propeller blade phase in radians `[0, TAU)`.
    #[serde(skip)]
    pub propeller_angle: f32,
    /// Per-wheel visual telemetry (compression, steer, spin, grounded).
    #[serde(skip)]
    pub wheel_visuals: Vec<WheelVisualState>,
}

fn compute_surface_indices(blocks: &[BlockCell]) -> Vec<usize> {
    let full_cubes: HashSet<Pos> = blocks
        .iter()
        .filter(|b| b.shape.is_none())
        .map(|b| b.local)
        .collect();
    blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| {
            if b.shape.is_some()
                || [
                    [1, 0, 0],
                    [-1, 0, 0],
                    [0, 1, 0],
                    [0, -1, 0],
                    [0, 0, 1],
                    [0, 0, -1],
                ]
                .iter()
                .any(|d| !full_cubes.contains(&[b.local[0] + d[0], b.local[1] + d[1], b.local[2] + d[2]]))
            {
                Some(i)
            } else {
                None
            }
        })
        .collect()
}

impl RigidContraption {
    /// Constructs a rigid body at `position` from a non-empty list of local blocks.
    pub fn from_blocks(id: u64, position: Vec3, blocks: Vec<BlockCell>) -> Self {
        let mass = mass::compute_mass_properties(&blocks);
        let balloons = buoyancy::detect_balloons(&blocks);
        let max_heat = blocks.iter().map(|b| b.heat).max().unwrap_or(0);
        let surface_indices = compute_surface_indices(&blocks);
        Self {
            id,
            position,
            velocity: [0.0; 3],
            orientation: IDENTITY_QUAT,
            angular_velocity: [0.0; 3],
            throttle: 0.0,
            burner_heat: max_heat,
            engine_rpm: 0.0,
            blocks,
            mass,
            balloons,
            grounded: false,
            surface_indices,
            propeller_angle: 0.0,
            wheel_visuals: Vec::new(),
        }
    }

    /// Populates skipped runtime caches (e.g. surface collision indices) after deserializing.
    pub fn ensure_caches(&mut self) {
        if self.surface_indices.is_empty() && !self.blocks.is_empty() {
            self.surface_indices = compute_surface_indices(&self.blocks);
        }
    }

    /// Recomputes mass properties and hot-air cavities after blocks change.
    pub fn refresh_structure(&mut self) {
        self.mass = mass::compute_mass_properties(&self.blocks);
        self.balloons = buoyancy::detect_balloons(&self.blocks);
        self.surface_indices = compute_surface_indices(&self.blocks);
    }

    /// Transforms a point in contraption-local coordinates into world coordinates.
    pub fn local_to_world(&self, local: Vec3) -> Vec3 {
        let rel = v_sub(local, self.mass.center_of_mass);
        let cm_world = v_add(self.position, self.mass.center_of_mass);
        v_add(cm_world, quat_rotate(self.orientation, rel))
    }

    /// Transforms a world coordinate into contraption-local coordinates.
    pub fn world_to_local(&self, world: Vec3) -> Vec3 {
        let cm_world = v_add(self.position, self.mass.center_of_mass);
        let rel = quat_rotate_inv(self.orientation, v_sub(world, cm_world));
        v_add(rel, self.mass.center_of_mass)
    }

    /// Advances the 6-DOF rigid body by `dt` seconds given pilot controls and a world solid query.
    pub fn step(
        &mut self,
        dt: f64,
        input: PilotInput,
        is_solid: impl Fn(Pos) -> bool,
    ) -> StepTelemetry {
        self.step_with_shapes(dt,input,|pos| -> &[[f64;6]] {
            if is_solid(pos) { &[[0.,0.,0.,1.,1.,1.]] } else { &[] }
        })
    }

    /// Like `step`, querying the actual local collision boxes (slabs, stairs, etc.).
    pub fn step_with_shapes<S: AsRef<[[f64;6]]>>(&mut self, dt:f64,input:PilotInput, shapes: impl Fn(Pos)->S) -> StepTelemetry {
        crate::rapier_world::step_vessels(&mut [self], &[input], dt, &shapes)
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    /// Snaps every contraption block back to unique world grid positions with nearest 90° yaw steps.
    /// Returns `(world_pos, cell_with_rotated_facing, cw_90_steps)`.
    pub fn snap_disassembly(&self) -> Vec<(Pos, BlockCell, i32)> {
        let (yaw_deg, _, _) = quat_to_yaw_pitch_roll(self.orientation);
        // Positive yaw turns counter-clockwise in Y-up; clockwise 90° steps = round(-yaw / 90).
        let cw_steps = ((-yaw_deg / 90.0).round() as i32).rem_euclid(4);
        let anchor_world = self.landing_anchor(cw_steps);
        let mut out = Vec::with_capacity(self.blocks.len());

        for cell in &self.blocks {
            let rotated = rotate_grid(cell.local, cw_steps);
            let target = [0, 1, 2].map(|i| anchor_world[i] + rotated[i]);
            let mut placed = cell.clone();
            placed.facing = cell.facing.rotate_cw(cw_steps);
            out.push((target, placed, cw_steps));
        }
        out
    }

    /// World cell of the local origin after snapping to `steps` clockwise quarter turns.
    pub fn landing_anchor(&self, steps: i32) -> Pos {
        let center = self.mass.center_of_mass;
        let [x, y, z] = v_sub([0.5; 3], center);
        let rotated = match steps { 1 => [-z, y, x], 2 => [-x, y, -z], 3 => [z, y, -x], _ => [x,y,z] };
        v_add(v_add(self.position, center), rotated).map(|v| v.floor() as i32)
    }
}

fn rotate_grid([x, y, z]: Pos, steps: i32) -> Pos {
    match steps { 1 => [-z,y,x], 2 => [-x,y,-z], 3 => [z,y,-x], _ => [x,y,z] }
}
