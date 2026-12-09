//! Onboard redstone and Create kinetic shaft/gearbox propagation inside 6-DOF vessels.

use std::collections::{HashMap, VecDeque};

use crate::catalog::{self, BlockRole, is_engine};
use crate::mass::BlockCell;
use crate::math::Pos;
use crate::sensors::{altitude_sensor_signal, velocity_sensor_signal};

const DIRS: [Pos; 6] = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 1, 0],
    [0, -1, 0],
    [0, 0, 1],
    [0, 0, -1],
];

/// Evaluated onboard mechanical & redstone signals driving actuators and propulsion.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OnboardNetworkState {
    pub kinetic_rpm: f32,
    pub has_kinetic_drivetrain: bool,
    pub connected_propellers: usize,
    pub redstone_burner_heat: u8,
    pub powered_steam_vents: Vec<usize>,
    pub redstone_brake: bool,
}

fn is_redstone_wire_or_gate(id: &str) -> bool {
    matches!(
        id,
        "minecraft:redstone_wire"
            | "minecraft:repeater"
            | "minecraft:comparator"
            | "simulated:redstone_inductor"
            | "simulated:redstone_accumulator"
    )
}

fn source_redstone_power(cell: &BlockCell, world_y: f64, speed_mps: f64) -> u8 {
    match cell.id.as_str() {
        "minecraft:redstone_block" | "minecraft:redstone_torch" | "minecraft:redstone_wall_torch" => 15,
        "minecraft:lever" | "simulated:throttle_lever" | "create:analog_lever" if cell.powered => 15,
        id if id.ends_with("_button") && cell.powered => 15,
        "simulated:altitude_sensor" => altitude_sensor_signal(world_y, 64.0, 256.0),
        "simulated:velocity_sensor" => velocity_sensor_signal(speed_mps, 30.0),
        _ => 0,
    }
}

fn kinetic_source_rpm(cell: &BlockCell) -> f32 {
    if is_engine(&cell.id) {
        return 64.0;
    }
    match cell.id.as_str() {
        "create:large_water_wheel" | "create:windmill_bearing" => 32.0,
        "create:water_wheel" => 16.0,
        "create:hand_crank" if cell.powered => 32.0,
        _ => 0.0,
    }
}

fn is_kinetic_part(cell: &BlockCell, redstone_at: u8) -> bool {
    if kinetic_source_rpm(cell) > 0.0 {
        return true;
    }
    if cell.id == "create:clutch" && redstone_at > 0 {
        return false;
    }
    let role = catalog::classify(&cell.id).role;
    if matches!(
        role,
        BlockRole::Propeller | BlockRole::GyroPropeller | BlockRole::WheelMount
    ) {
        return true;
    }
    matches!(
        cell.id.as_str(),
        "create:shaft"
            | "create:cogwheel"
            | "create:large_cogwheel"
            | "create:gearbox"
            | "create:vertical_gearbox"
            | "create:encased_chain_drive"
            | "create:clutch"
            | "create:gearshift"
            | "simulated:directional_gearshift"
            | "simulated:analog_transmission"
    ) || cell.id.ends_with("_encased_shaft")
}

/// Propagates onboard redstone (15-block Manhattan/conductor BFS) and Create shafts/engines.
pub fn evaluate_onboard(
    blocks: &[BlockCell],
    world_y: f64,
    speed_mps: f64,
) -> OnboardNetworkState {
    if blocks.is_empty() {
        return OnboardNetworkState::default();
    }

    let index_by_pos: HashMap<Pos, usize> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.local, i))
        .collect();

    // 1. Onboard redstone BFS
    let mut signal = vec![0_u8; blocks.len()];
    let mut rqueue: VecDeque<usize> = VecDeque::new();
    for (idx, cell) in blocks.iter().enumerate() {
        let s = source_redstone_power(cell, world_y, speed_mps);
        if s > 0 {
            signal[idx] = s;
            rqueue.push_back(idx);
        }
    }

    while let Some(idx) = rqueue.pop_front() {
        let cur_sig = signal[idx];
        let pos = blocks[idx].local;
        let source_like = source_redstone_power(&blocks[idx], world_y, speed_mps) > 0;
        let conductor = source_like || is_redstone_wire_or_gate(&blocks[idx].id);
        let next_sig = if source_like || blocks[idx].id == "minecraft:repeater" {
            cur_sig
        } else {
            cur_sig.saturating_sub(1)
        };
        if !conductor || next_sig == 0 {
            continue;
        }
        for d in DIRS {
            let np = [pos[0] + d[0], pos[1] + d[1], pos[2] + d[2]];
            if let Some(&nidx) = index_by_pos.get(&np)
                && signal[nidx] < next_sig
            {
                signal[nidx] = next_sig;
                rqueue.push_back(nidx);
            }
        }
    }

    let mut redstone_burner_heat = 0_u8;
    let mut powered_steam_vents = Vec::new();
    let mut redstone_brake = false;
    for (idx, cell) in blocks.iter().enumerate() {
        let sig = signal[idx];
        match catalog::classify(&cell.id).role {
            BlockRole::Burner if sig > 0 => {
                redstone_burner_heat = redstone_burner_heat.max(sig.min(15));
            }
            BlockRole::SteamVent if sig > 0 => {
                powered_steam_vents.push(idx);
            }
            BlockRole::WheelMount if sig > 0 => {
                redstone_brake = true;
            }
            _ => {}
        }
    }

    // 2. Onboard Create kinetic shaft/gearbox connected-component BFS
    let mut visited = vec![false; blocks.len()];
    let mut best_rpm = 0.0_f32;
    let mut has_drivetrain = false;
    let mut connected_props = 0_usize;

    for start in 0..blocks.len() {
        if visited[start] || !is_kinetic_part(&blocks[start], signal[start]) {
            continue;
        }
        visited[start] = true;
        let mut comp_rpm = 0.0_f32;
        let mut props = 0_usize;
        let mut has_actuator = false;
        let mut queue = VecDeque::new();
        queue.push_back(start);

        while let Some(idx) = queue.pop_front() {
            let cell = &blocks[idx];
            comp_rpm += kinetic_source_rpm(cell);
            let role = catalog::classify(&cell.id).role;
            match role {
                BlockRole::Propeller | BlockRole::GyroPropeller => {
                    props += 1;
                    has_actuator = true;
                }
                BlockRole::WheelMount => {
                    has_actuator = true;
                }
                _ => {}
            }
            for d in DIRS {
                let np = [
                    cell.local[0] + d[0],
                    cell.local[1] + d[1],
                    cell.local[2] + d[2],
                ];
                if let Some(&nidx) = index_by_pos.get(&np)
                    && !visited[nidx]
                    && is_kinetic_part(&blocks[nidx], signal[nidx])
                {
                    visited[nidx] = true;
                    queue.push_back(nidx);
                }
            }
        }

        if comp_rpm > 0.0 && has_actuator {
            has_drivetrain = true;
            best_rpm = (best_rpm + comp_rpm).min(256.0);
            connected_props += props;
        }
    }

    OnboardNetworkState {
        kinetic_rpm: best_rpm,
        has_kinetic_drivetrain: has_drivetrain,
        connected_propellers: connected_props,
        redstone_burner_heat,
        powered_steam_vents,
        redstone_brake,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::Facing;

    #[test]
    fn redstone_lever_powers_burner_and_steam_vent_over_wire() {
        let mut lever = BlockCell::new([0, 0, 0], "minecraft:lever", Facing::North);
        lever.powered = true;
        let wire = BlockCell::new([1, 0, 0], "minecraft:redstone_wire", Facing::North);
        let burner = BlockCell::new([2, 0, 0], "aeronautics:adjustable_burner", Facing::North);
        let vent = BlockCell::new([1, 1, 0], "aeronautics:steam_vent", Facing::North);

        let net = evaluate_onboard(&[lever, wire, burner, vent], 64.0, 0.0);
        assert_eq!(net.redstone_burner_heat, 14);
        assert_eq!(net.powered_steam_vents, vec![3]);
    }

    #[test]
    fn kinetic_shaft_connects_engine_to_propeller_and_clutch_cuts_flow() {
        let engine = BlockCell::new([0, 0, 0], "simulated:black_portable_engine", Facing::North);
        let shaft = BlockCell::new([0, 0, -1], "create:shaft", Facing::North);
        let prop = BlockCell::new([0, 0, -2], "aeronautics:wooden_propeller", Facing::North);
        let linked = evaluate_onboard(&[engine.clone(), shaft, prop.clone()], 64.0, 0.0);
        assert!(linked.has_kinetic_drivetrain);
        assert!((linked.kinetic_rpm - 64.0).abs() < 1e-4);
        assert_eq!(linked.connected_propellers, 1);

        let clutch = BlockCell::new([0, 0, -1], "create:clutch", Facing::North);
        let mut lever = BlockCell::new([1, 0, -1], "minecraft:lever", Facing::North);
        lever.powered = true;
        let cut = evaluate_onboard(&[engine, clutch, prop, lever], 64.0, 0.0);
        assert!(!cut.has_kinetic_drivetrain);
        assert_eq!(cut.kinetic_rpm, 0.0);
    }

    #[test]
    fn altitude_sensor_drives_redstone_at_elevation() {
        let sensor = BlockCell::new([0, 0, 0], "simulated:altitude_sensor", Facing::North);
        let vent = BlockCell::new([1, 0, 0], "aeronautics:steam_vent", Facing::North);
        let low = evaluate_onboard(&[sensor.clone(), vent.clone()], 64.0, 0.0);
        assert!(low.powered_steam_vents.is_empty());

        let high = evaluate_onboard(&[sensor, vent], 192.0, 0.0);
        assert_eq!(high.powered_steam_vents, vec![1]);
    }
}