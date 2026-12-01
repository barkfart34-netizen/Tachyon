//! Authoritative 20 TPS server simulation, assembly/disassembly, interactions, and `/aero` commands.

use std::collections::{HashMap, HashSet};
use create_kinetics::{Axis, Dir};
use create_kinetics::rules::{chassis, contraption::{State as CreateState, Transform}, super_glue::{GlueBox, GlueSet, minimised}};
use serde::{Serialize, Deserialize};
use crate::transfer::{self, CargoBlock, Cell, Edit, error};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use aeronautics_physics::math::{Vec3, v_len, v_sub};
use aeronautics_physics::{
    Facing, PilotInput, Pos, RigidContraption, StepTelemetry, TireKind, WorldBlockSample,
    assembly::assemble_connected, burner_state_for_heat,
};
use mod_api::{
    BlockMetadata, BlockState, BlockStateRecord, BlockUpdateFlags, Command as GameCommand,
    CommandInvocation, CommandSource, Flow, Hand, HostBlockStates, InteractionResult, PayloadBytes,
    PayloadId, PlayerRef, RightClickBlockEvent, RightClickItemEvent, ServerHost, SoundSource,
    Text,
};

use crate::net::{
    ACTION_BURNER_DOWN, ACTION_BURNER_UP, ACTION_DISASSEMBLE, ACTION_INTERACT_VESSEL,
    ACTION_TOGGLE_PILOT, PAYLOAD_ID, PilotPacket, ServerMsg, snapshot_from,
};

const USAGES: [(&str, u8); 5] = [
    ("aero", 0),
    ("aero assemble", 0),
    ("aero land", 0),
    ("aero pilot", 0),
    ("aero status", 0),
];
const MAX_BLOCKS: usize = 2048;

#[derive(Clone, Serialize, Deserialize)]
struct ActiveVessel {
    dimension: String,
    body: RigidContraption,
    cargo: Vec<CargoBlock>,
    glue: Vec<[Pos; 2]>,
    #[serde(default)]
    super_glue: Vec<[Pos; 2]>,
    #[serde(skip)]
    telemetry: StepTelemetry,
    #[serde(skip)]
    pilot: Option<u128>,
    #[serde(skip)]
    pilot_seat: Option<Pos>,
    #[serde(skip)]
    last_input: PilotInput,
}

impl ActiveVessel {
    fn has_valid_cargo(&self) -> bool {
        let blocks = &self.body.blocks;
        if !(1..=MAX_BLOCKS).contains(&blocks.len()) || blocks.len() != self.cargo.len() {
            return false;
        }
        let mut positions = HashSet::with_capacity(blocks.len());
        blocks.iter().zip(&self.cargo).all(|(block, cargo)| {
            let name = cargo.state.split('[').next().unwrap_or_default();
            name == block.id && positions.insert(block.local)
        })
    }

    fn snapshot(&self) -> crate::net::VesselSnapshot {
        let mut snap = snapshot_from(&self.body, &self.dimension, self.pilot, self.telemetry);
        snap.pilot_seat = self.pilot_seat;
        for (block, cargo) in snap.blocks.iter_mut().zip(&self.cargo) {
            if cargo.state != block.block_id {
                block.state = Some(cargo.state.clone());
            }
        }
        snap
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct State {
    next_id: u64,
    vessels: HashMap<u64, ActiveVessel>,
    #[serde(skip)]
    pilots: HashMap<u128, u64>,
    #[serde(with = "position_map")]
    mounted_tires: HashMap<(String, Pos), TireKind>,
    #[serde(with = "position_map")]
    burner_heat: HashMap<(String, Pos), u8>,
    #[serde(skip)]
    glue_first_corner: HashMap<u128, (String, Pos)>,
    #[serde(skip)]
    last_block_click: HashMap<u128, i64>,
    glued_boxes: HashMap<String, Vec<[Pos; 2]>>,
    #[serde(skip)]
    loaded: bool,
}

// JSON object keys cannot represent (dimension, block position).
mod position_map {
    use super::*;
    pub fn serialize<T: Serialize, S: serde::Serializer>(map: &HashMap<(String, Pos), T>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(map.iter())
    }
    pub fn deserialize<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(d: D) -> Result<HashMap<(String, Pos), T>, D::Error> {
        Ok(Vec::<((String, Pos), T)>::deserialize(d)?.into_iter().collect())
    }
}

fn save_path() -> mod_api::ConfigPath { mod_api::ConfigPath::new("vessels-v1.json").expect("static path") }

pub(crate) fn load(host: &dyn ServerHost) {
    WORLD_RUNNING.store(true, Ordering::Relaxed);
    let result = match host.world_data_files().read(&save_path()) {
        Ok(bytes) => serde_json::from_slice::<State>(&bytes).map_err(|e| e.to_string()),
        Err(mod_api::ConfigFileError::NotFound) => Ok(State::default()),
        Err(err) => Err(err.to_string()),
    };
    let mut s = lock();
    *s = State::default();
    match result {
        Ok(mut saved) if saved.vessels.iter().all(|(id,v)| *id != 0 && *id <= saved.next_id && *id == v.body.id && v.has_valid_cargo()) => {
            for v in saved.vessels.values_mut() {
                v.body.ensure_caches();
            }
            saved.loaded = true;
            *s = saved;
        }
        Ok(_) => log::error!("Aeronautics: inconsistent vessel or cargo records; saves disabled"),
        Err(err) => log::error!("Aeronautics: could not load vessel save: {err}; saves disabled"),
    }
}

fn persist(host: &dyn ServerHost, s: &State) -> Result<(), Text> {
    if !s.loaded { return Err(error("save")); }
    let bytes = serde_json::to_vec(s).map_err(|_| error("save"))?;
    host.world_data_files().write(&save_path(), &bytes).map_err(|e| {
        log::error!("Aeronautics vessel save: {e}");
        error("save")
    })
}

fn commit_transfer(host: &mut dyn ServerHost, next: &State, before: &GlueSet, after: &GlueSet) -> Result<(), Text> {
    if before == after { return persist(host,next); }
    mod_create::write_super_glue(host,after).map_err(|_| error("write"))?;
    if let Err(e) = persist(host,next) {
        mod_create::write_super_glue(host,before).map_err(|_| error("rollback"))?;
        return Err(e);
    }
    Ok(())
}

pub(crate) fn save(host: &dyn ServerHost) {
    let s = lock();
    if s.loaded { let _ = persist(host, &s); }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);
static WORLD_RUNNING: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_world_running(running: bool) {
    WORLD_RUNNING.store(running, Ordering::Relaxed);
}

fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn clear() {
    WORLD_RUNNING.store(true, Ordering::Relaxed);
    *lock() = State::default();
}

pub(crate) fn player_logged_in(host: &mut dyn ServerHost, player_uuid: u128) {
    let snaps: Vec<_> = {
        let s = lock();
        s.vessels
            .values()
            .map(ActiveVessel::snapshot)
            .collect()
    };
    for snap in snaps {
        send_to_player(host, player_uuid, &ServerMsg::Snapshot(snap));
    }
}

pub(crate) fn player_logged_out(host: &mut dyn ServerHost, player_uuid: u128) {
    let updated = {
        let mut s = lock();
        s.glue_first_corner.remove(&player_uuid);
        if let Some(vid) = s.pilots.remove(&player_uuid)
            && let Some(v) = s.vessels.get_mut(&vid)
            && v.pilot == Some(player_uuid)
        {
            v.pilot = None;
            v.pilot_seat = None;
            v.last_input = PilotInput::default();
            Some(v.snapshot())
        } else {
            None
        }
    };
    if let Some(snap) = updated {
        broadcast_msg(host, &ServerMsg::Snapshot(snap));
    }
}

fn player_dim(host: &dyn ServerHost, player: PlayerRef) -> String {
    player
        .dimension(host)
        .map_or_else(|| "minecraft:overworld".to_owned(), |id| id.to_string())
}

fn with_prop(host: &dyn ServerHost, state: BlockState, key: &str, value: &str) -> Option<BlockState> {
    host.block_states()
        .with(BlockStateRecord::from(&state), key, value)
        .ok()
        .map(Into::into)
}

fn tell(host: &mut dyn ServerHost, uuid: u128, msg: &str) {
    if let Some(player) = host.player(uuid) {
        let _ = player.tell(host, Text::literal(format!("[Create Aeronautics] {msg}")));
    }
}

fn send_to_player(host: &mut dyn ServerHost, uuid: u128, msg: &ServerMsg) {
    if let Some(player) = host.player(uuid) {
        let channel = PayloadId(PAYLOAD_ID.to_owned());
        let _ = player.send_payload(host, &channel, PayloadBytes(msg.encode()));
    }
}

fn parse_state_props(state_text: &str) -> (String, Facing, bool, String) {
    let mut parts = state_text.splitn(2, '[');
    let id = parts.next().unwrap_or("").to_owned();
    let mut facing = Facing::North;
    let mut powered = false;
    let mut variant = String::new();
    if let Some(props) = parts.next().and_then(|p| p.strip_suffix(']')) {
        for kv in props.split(',') {
            if let Some((k, v)) = kv.split_once('=') {
                if k == "facing"
                    && let Some(f) = Facing::from_name(v)
                {
                    facing = f;
                } else if k == "axis" {
                    facing = match v {
                        "x" => Facing::East,
                        "y" => Facing::Up,
                        _ => Facing::North,
                    };
                } else if k == "powered" {
                    powered = v == "true";
                } else if k == "variant" {
                    variant = v.to_owned();
                }
            }
        }
    }
    (id, facing, powered, variant)
}

fn broadcast_msg(host: &mut dyn ServerHost, msg: &ServerMsg) {
    let bytes = msg.encode();
    let channel = PayloadId(PAYLOAD_ID.to_owned());
    let players = host.players().server_players();
    for player in players {
        let _ = player.send_payload(host, &channel, PayloadBytes(bytes.clone()));
    }
}

fn tell_error(host: &mut dyn ServerHost, uuid: u128, message: Text) {
    if let Some(player) = host.player(uuid) { let _ = player.tell(host, message); }
}

pub(crate) fn assemble_at(
    host: &mut dyn ServerHost,
    dimension: &str,
    origin: Pos,
    pilot_uuid: Option<u128>,
) -> Result<(u64, usize), Text> {
    let level = host.level(dimension).filter(|l| l.in_place(&*host)).ok_or_else(|| error("unloaded"))?;
    let mut next = lock().clone();
    if !next.loaded { return Err(error("save")); }
    let id = next.next_id.checked_add(1).ok_or_else(|| error("save"))?;
    let glue = GlueSet::new(next.glued_boxes.get(dimension).into_iter().flatten()
        .map(|[a,b]| GlueBox::span(*a,*b)).collect());
    let missing = std::cell::Cell::new(false);
    let create_glue = mod_create::read_super_glue(host).map_err(|_| error("save"))?;

    let read_block = |pos: Pos| -> Option<WorldBlockSample> {
        let Some(state) = level.block_state(&*host, pos) else { missing.set(true); return None };
        let Some(text) = host.block_state_string(state) else { missing.set(true); return None };
        let (block_id, facing, powered, variant) = parse_state_props(&text);
        if block_id.is_empty() {
            return None;
        }
        let key = (dimension.to_owned(), pos);
        let tire = next.mounted_tires.get(&key).copied();
        let heat = next.burner_heat.get(&key).copied().unwrap_or_else(|| {
            if block_id == "aeronautics:adjustable_burner" {
                if !powered {
                    0
                } else if variant == "soulful" {
                    14
                } else {
                    8
                }
            } else if block_id == "create:blaze_burner" {
                8
            } else {
                0
            }
        });
        Some(WorldBlockSample {
            id: block_id,
            facing,
            powered,
            heat,
            tire,
        })
    };

    let sticky = |pos, face| level.block_state(&*host, pos).and_then(|s| host.block_state_string(s))
        .filter(|s| s.starts_with("create:") && s.contains("chassis"))
        .map(|s| CreateState::parse(&s)).is_some_and(|s| chassis::is_chassis(&s.name) && chassis::is_sticky(&s, face));
    let connected = |a: Pos, b: Pos| {
        let dir = Dir::from_normal([0,1,2].map(|i| b[i]-a[i])).expect("six-neighbour traversal");
        glue.glued(a,dir) || create_glue.glued(a,dir) || sticky(a,dir) || sticky(b,dir.opposite())
    };
    let assembled = assemble_connected(id, origin, MAX_BLOCKS, read_block, connected);
    if missing.get() { return Err(error("unloaded")); }
    let mut contraption = assembled.map_err(|e| match e {
        aeronautics_physics::AssemblyError::Empty => error("empty"),
        aeronautics_physics::AssemblyError::TooLarge { .. } => error("limit"),
        aeronautics_physics::AssemblyError::BlockedByUnmovable { .. } => error("anchor"),
    })?;
    let air = host.block_state_id("minecraft:air").ok_or_else(|| error("state"))?;
    let positions: Vec<Pos> = contraption.blocks.iter().map(|c| [0,1,2].map(|i| origin[i]+c.local[i])).collect();
    let mut edits = Vec::with_capacity(positions.len());
    let mut cargo = Vec::with_capacity(positions.len());
    for (&pos, cell) in positions.iter().zip(&mut contraption.blocks) {
        let before = Cell::capture(host, level, pos)?;
        let boxes = level.block_shape(&*host, before.state, pos, mod_api::BlockShapeKind::Collision).ok_or_else(|| error("unloaded"))?;
        let shape: Vec<_> = boxes.iter().filter(|b| (0..3).all(|i| b[i] < b[i+3])).map(|b| b.map(|v| v as f32)).collect();
        if shape != [[0.,0.,0.,1.,1.,1.]] { cell.shape = Some(shape); }
        cargo.push(before.pack(host)?);
        edits.push(Edit { pos, before, after: Cell::empty(air) });
        next.mounted_tires.remove(&(dimension.to_owned(), pos));
        next.burner_heat.remove(&(dimension.to_owned(), pos));
    }

    let count = contraption.blocks.len();
    let telemetry = StepTelemetry {
        altitude: contraption.position[1] + contraption.mass.center_of_mass[1],
        ..Default::default()
    };

    let mut carried = Vec::new();
    let mut remaining = create_glue.clone();
    let mut super_glue = Vec::new();
    remaining.boxes.retain(|zone| {
        if let Some(captured) = minimised(zone,&positions) {
            let local = captured.relative_to(origin);
            super_glue.push([local.min,local.max]);
            false
        } else { true }
    });
    if let Some(boxes) = next.glued_boxes.get_mut(dimension) {
        boxes.retain(|[a,b]| {
            if let Some(zone) = minimised(&GlueBox::span(*a,*b), &positions) {
                let local = zone.relative_to(origin);
                carried.push([local.min, local.max]);
                false
            } else { true }
        });
    }
    if let Some(uuid) = pilot_uuid && let Some(old_id) = next.pilots.insert(uuid,id)
        && let Some(old_v) = next.vessels.get_mut(&old_id) {
        old_v.pilot = None;
        old_v.pilot_seat = None;
        old_v.last_input = PilotInput::default();
    }
    next.next_id = id;
    let vessel = ActiveVessel {
                dimension: dimension.to_owned(),
                body: contraption,
                cargo,
                glue: carried,
                super_glue,
                telemetry,
                pilot: pilot_uuid,
                pilot_seat: None,
                last_input: PilotInput::default(),
    };
    let snap = vessel.snapshot();
    next.vessels.insert(id, vessel);
    transfer::apply(host, level, &edits, |host| commit_transfer(host, &next, &create_glue, &remaining))?;
    *lock() = next;

    broadcast_msg(host, &ServerMsg::Snapshot(snap));
    if let Some(uuid) = pilot_uuid {
        send_to_player(host, uuid, &ServerMsg::SetLocalPilot(id));
    }
    Ok((id, count))
}

pub(crate) fn disassemble_vessel(
    host: &mut dyn ServerHost,
    vessel_id: u64,
    actor_uuid: Option<u128>,
) -> Result<usize, Text> {
    let mut next = lock().clone();
    let vessel = next.vessels.remove(&vessel_id).ok_or_else(|| error("missing"))?;
    if let Some(uuid) = vessel.pilot { next.pilots.remove(&uuid); }
    let level = host.level(&vessel.dimension).filter(|l| l.in_place(&*host)).ok_or_else(|| error("unloaded"))?;

    let snapped = vessel.body.snap_disassembly();
    let count = snapped.len();
    let (_, _, steps) = snapped.first().ok_or_else(|| error("empty"))?;
    let transform = Transform { offset: vessel.body.landing_anchor(*steps), axis: Axis::Y, quarters: -*steps };
    let mut edits = Vec::with_capacity(count);
    for ((pos, cell, _), cargo) in snapped.iter().zip(&vessel.cargo) {
        let before = Cell::capture(host, level, *pos)?;
        if !host.block_state_string(before.state).is_some_and(|s| matches!(s.as_str(), "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air")) {
            return Err(Text::translate("tachyon_aeronautics.transfer.blocked", pos.iter().map(|v| Text::literal(v.to_string())).collect()));
        }
        let after = cargo.unpack(host, &transform)?;
        edits.push(Edit { pos: *pos, before, after });
        if cell.id == "aeronautics:adjustable_burner" {
            next.burner_heat.insert((vessel.dimension.clone(), *pos), cell.heat);
        }
        if let Some(tire) = cell.tire {
            next.mounted_tires.insert((vessel.dimension.clone(), *pos), tire);
        }
    }

    let zones = next.glued_boxes.entry(vessel.dimension.clone()).or_default();
    for [a,b] in vessel.glue {
        let zone = GlueBox::span(a,b).transformed(&transform);
        if !zones.contains(&[zone.min,zone.max]) { zones.push([zone.min,zone.max]); }
    }
    let create_glue = mod_create::read_super_glue(host).map_err(|_| error("save"))?;
    let mut restored = create_glue.clone();
    for [a,b] in vessel.super_glue { restored.add(GlueBox::span(a,b).transformed(&transform)); }
    transfer::apply(host, level, &edits, |host| commit_transfer(host, &next, &create_glue, &restored))?;
    *lock() = next;

    if let Some(pilot) = vessel.pilot {
        send_to_player(host, pilot, &ServerMsg::SetLocalPilot(0));
    }
    broadcast_msg(host, &ServerMsg::Remove(vessel_id));
    if let Some(uuid) = actor_uuid {
        tell(host, uuid, &format!("Kendaraan didaratkan ({count} blok dipasang kembali)."));
    }
    Ok(count)
}

pub(crate) fn on_client_packet(host: &mut dyn ServerHost, player_uuid: u128, data: &[u8]) {
    let Some(pkt) = PilotPacket::decode(data) else { return };
    match pkt.action {
        crate::net::ACTION_GLUE_VIEW => send_glue_view(host, player_uuid),
        ACTION_INTERACT_VESSEL => {
            let held_id = host
                .player(player_uuid)
                .and_then(|p| host.living(p.entity()))
                .and_then(|l| l.equipment(&*host, mod_api::EquipmentSlot::MainHand))
                .map(|st| st.item().id(&*host))
                .unwrap_or_default();
            try_interact_vessel(host, player_uuid, None, &held_id);
        }
        ACTION_DISASSEMBLE => {
            let target_id = lock().pilots.get(&player_uuid).copied();
            if let Some(id) = target_id && let Err(e) = disassemble_vessel(host, id, Some(player_uuid)) {
                tell_error(host, player_uuid, e);
            }
        }
        ACTION_TOGGLE_PILOT => {
            toggle_pilot_nearest(host, player_uuid);
        }
        ACTION_BURNER_UP | ACTION_BURNER_DOWN => {
            let mut snap_to_send = None;
            let mut new_heat = None;
            {
                let mut s = lock();
                if let Some(&vid) = s.pilots.get(&player_uuid)
                    && let Some(v) = s.vessels.get_mut(&vid)
                {
                    if pkt.action == ACTION_BURNER_UP {
                        v.body.burner_heat = (v.body.burner_heat + 3).min(15);
                    } else {
                        v.body.burner_heat = v.body.burner_heat.saturating_sub(3);
                    }
                    new_heat = Some(v.body.burner_heat);
                    snap_to_send = Some(v.snapshot());
                }
            }
            if let Some(snap) = snap_to_send {
                broadcast_msg(host, &ServerMsg::Snapshot(snap));
            }
            if let Some(heat) = new_heat {
                let (_, variant) = burner_state_for_heat(heat);
                tell(host, player_uuid, &format!("Daya burner: {heat}/15 ({variant})"));
            }
        }
        _ => {
            let mut s = lock();
            if let Some(v) = s.vessels.get_mut(&pkt.vessel_id)
                && v.pilot == Some(player_uuid)
            {
                v.last_input = pkt.input.clamped();
            }
        }
    }
}

fn toggle_pilot_nearest(host: &mut dyn ServerHost, player_uuid: u128) {
    let Some(player) = host.player(player_uuid) else { return };
    let dim = player_dim(host, player);
    let Some(ppos) = player.entity().position(host) else { return };

    let mut snap_to_send = None;
    let mut pilot_vid: Option<u64> = None;
    let msg: Option<String>;

    {
        let mut s = lock();
        if let Some(cur_id) = s.pilots.remove(&player_uuid) {
            if let Some(v) = s.vessels.get_mut(&cur_id) {
                v.pilot = None;
                v.pilot_seat = None;
                v.last_input = PilotInput::default();
                snap_to_send = Some(v.snapshot());
            }
            pilot_vid = Some(0);
            msg = Some("Keluar dari kendali kemudi.".to_owned());
        } else {
            let best_id = s
                .vessels
                .values()
                .filter(|v| v.dimension == dim && v.pilot.is_none())
                .map(|v| (v.body.id, v_len(v_sub(ppos, v.body.position))))
                .filter(|(_, d)| *d <= 14.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(id, _)| id);
            if let Some(vid) = best_id {
                if let Some(v) = s.vessels.get_mut(&vid) {
                    v.pilot = Some(player_uuid);
                    let blocks_len = v.body.blocks.len();
                    snap_to_send = Some(v.snapshot());
                    pilot_vid = Some(vid);
                    msg = Some(format!("Mengendalikan kendaraan #{vid} ({blocks_len} blok)."));
                    s.pilots.insert(player_uuid, vid);
                } else {
                    msg = None;
                }
            } else {
                msg = Some("Tidak ada kendaraan aktif dalam jangkauan 14 blok. Klik physics_assembler atau jalankan /aero assemble.".to_owned());
            }
        }
    }

    if let Some(vid) = pilot_vid {
        send_to_player(host, player_uuid, &ServerMsg::SetLocalPilot(vid));
    }
    if let Some(snap) = snap_to_send {
        broadcast_msg(host, &ServerMsg::Snapshot(snap));
    }
    if let Some(text) = msg {
        tell(host, player_uuid, &text);
    }
}

pub(crate) fn right_click_block(
    host: &mut dyn ServerHost,
    event: &mut RightClickBlockEvent<'_>,
) -> Flow {
    if event.click.hand != Hand::Main {
        return Flow::Continue;
    }
    let pos = event.click.pos;
    let player_uuid = event.click.player;
    let Some(player) = host.player(player_uuid) else { return Flow::Continue };
    let dimension = player_dim(host, player);
    let Some(level) = host.level(&dimension) else { return Flow::Continue };
    let Some(state) = level.block_state(&*host, pos) else { return Flow::Continue };
    let Some(state_str) = host.block_state_string(state) else { return Flow::Continue };
    let (block_id, _, _, _) = parse_state_props(&state_str);
    let held_id = event
        .click
        .stack
        .map(|st| st.item().id(&*host))
        .unwrap_or_default();
    if let Some(tick) = level.game_time(&*host) {
        lock().last_block_click.insert(player_uuid, tick);
    }

    if held_id != "simulated:honey_glue" {
        let block_dist = crate::interact::player_eye_and_look(&*host, player)
            .map(|(eye, _)| v_len(v_sub(event.click.hit.point, eye)));
        if try_interact_vessel(host, player_uuid, block_dist, &held_id) {
            *event.cancellation_result = InteractionResult::Consume;
            return Flow::Cancel;
        }
    }

    if held_id == "simulated:honey_glue" {
        let mut s = lock();
        if !s.loaded {
            drop(s);
            tell_error(host, player_uuid, error("save"));
            *event.cancellation_result = InteractionResult::Consume;
            return Flow::Cancel;
        }
        if let Some((first_dim, first)) = s.glue_first_corner.remove(&player_uuid)
            && first_dim == dimension
        {
            let lo = [first[0].min(pos[0]), first[1].min(pos[1]), first[2].min(pos[2])];
            let hi = [first[0].max(pos[0]), first[1].max(pos[1]), first[2].max(pos[2])];
            let dx = hi[0] - lo[0] + 1;
            let dy = hi[1] - lo[1] + 1;
            let dz = hi[2] - lo[2] + 1;
            if dx <= 32 && dy <= 32 && dz <= 32 {
                let zones = s.glued_boxes.entry(dimension.clone()).or_default();
                if !zones.contains(&[lo, hi]) { zones.push([lo, hi]); }
                let count = zones.len();
                drop(s);
                crate::glue::effect(host, level, pos);
                let _ = level.play_sound(
                    host,
                    "minecraft:block.honey_block.place",
                    [f64::from(pos[0]) + 0.5, f64::from(pos[1]) + 0.5, f64::from(pos[2]) + 0.5],
                    SoundSource::Blocks,
                    0.8,
                    1.0,
                );
                tell(
                    host,
                    player_uuid,
                    &format!("Honey Glue merekatkan area {dx}x{dy}x{dz} blok (total zona lem: {count})."),
                );
            } else {
                drop(s);
                tell(host, player_uuid, "Area Honey Glue terlalu besar (maks 32 blok per sisi).");
            }
        } else {
            s.glue_first_corner.insert(player_uuid, (dimension, pos));
            drop(s);
            tell(
                host,
                player_uuid,
                &format!(
                    "Honey Glue: titik pertama di [{}, {}, {}]. Klik titik kedua untuk merekatkan area.",
                    pos[0], pos[1], pos[2]
                ),
            );
        }
        send_glue_view(host, player_uuid);
        *event.cancellation_result = InteractionResult::Consume;
        return Flow::Cancel;
    }

    if held_id == "simulated:contraption_diagram" {
        let (zones, vessel_info) = {
            let s = lock();
            let z = s.glued_boxes.get(&dimension).map_or(0, Vec::len);
            let vi = s.vessels.values().find(|v| v.dimension == dimension).map(|v| {
                (
                    v.body.id,
                    v.body.blocks.len(),
                    v.body.mass.total_mass,
                    v.telemetry.altitude,
                )
            });
            (z, vi)
        };
        let msg = if let Some((id, count, mass, alt)) = vessel_info {
            format!(
                "Diagram Kontrapsi: kapal aktif #{id} — {count} blok, massa {mass:.0} kg, alt {alt:.1} m, zona lem {zones}."
            )
        } else {
            format!(
                "Diagram Kontrapsi pada {block_id} [{}, {}, {}]: {zones} zona Honey Glue siap dirakit via Physics Assembler / Steering Wheel.",
                pos[0], pos[1], pos[2]
            )
        };
        tell(host, player_uuid, &msg);
        *event.cancellation_result = InteractionResult::Consume;
        return Flow::Cancel;
    }

    if block_id == "offroad:wheel_mount"
        && let Some(tire) = TireKind::from_item_id(&held_id)
    {
        lock()
            .mounted_tires
            .insert((dimension, pos), tire);
        tell(host, player_uuid, &format!("Memasang {held_id} pada Wheel Mount."));
        *event.cancellation_result = InteractionResult::Consume;
        return Flow::Cancel;
    }

    if block_id == "aeronautics:adjustable_burner" {
        let next_heat = {
            let mut s = lock();
            let entry = s.burner_heat.entry((dimension.clone(), pos)).or_insert(0);
            *entry = match *entry {
                0 => 5,
                1..=5 => 10,
                6..=10 => 15,
                _ => 0,
            };
            *entry
        };
        let (powered, variant) = burner_state_for_heat(next_heat);
        let mut updated_state = state;
        if let Some(next) = with_prop(host, updated_state, "powered", if powered { "true" } else { "false" }) {
            updated_state = next;
        }
        if let Some(next) = with_prop(host, updated_state, "variant", variant) {
            updated_state = next;
        }
        let _ = level.set_block(
            host,
            pos,
            updated_state,
            BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS,
        );
        tell(host, player_uuid, &format!("Burner level: {next_heat}/15 ({variant})."));
        *event.cancellation_result = InteractionResult::Consume;
        return Flow::Cancel;
    }

    if block_id == "simulated:physics_assembler" || held_id == "simulated:creative_physics_staff" {
        match assemble_at(host, &dimension, pos, None) {
            Ok((id, count)) => {
                tell(
                    host,
                    player_uuid,
                    &format!("Kendaraan #{id} dirakit ({count} blok)! Naik ke kursi/dek lalu tekan V, tombol Pilot, atau /aero pilot untuk mengemudi (/aero land untuk mendarat)."),
                );
            }
            Err(err) => tell_error(host, player_uuid, err),
        }
        *event.cancellation_result = InteractionResult::Consume;
        return Flow::Cancel;
    }

    if block_id == "simulated:steering_wheel" || aeronautics_physics::is_seat(&block_id) {
        let has_vessel = { lock().vessels.values().any(|v| v.dimension == dimension) };
        if has_vessel {
            toggle_pilot_nearest(host, player_uuid);
            *event.cancellation_result = InteractionResult::Consume;
            return Flow::Cancel;
        } else if block_id == "simulated:steering_wheel" {
            match assemble_at(host, &dimension, pos, None) {
                Ok((id, count)) => {
                    tell(
                        host,
                        player_uuid,
                        &format!("Kendaraan #{id} dirakit ({count} blok)! Klik kemudi/kursi atau tekan V untuk mulai mengemudi (/aero land untuk mendarat)."),
                    );
                }
                Err(err) => tell_error(host, player_uuid, err),
            }
            *event.cancellation_result = InteractionResult::Consume;
            return Flow::Cancel;
        }
    }

    Flow::Continue
}

fn send_glue_view(host: &mut dyn ServerHost, uuid: u128) {
    let Some(player) = host.player(uuid) else { return };
    if !crate::glue::holding(host, player) { return; }
    let Some(pos) = player.entity().position(&*host) else { return };
    let dimension = player_dim(host, player);
    let s = lock();
    let zones = s.glued_boxes.get(&dimension).into_iter().flatten().filter(|[lo,hi]| {
        (0..3).all(|i| f64::from(lo[i])-32. <= pos[i] && pos[i] <= f64::from(hi[i])+33.)
    }).take(128).copied().collect();
    let first = s.glue_first_corner.get(&uuid).filter(|(d,_)| d == &dimension).map(|(_,p)| *p);
    drop(s);
    send_to_player(host,uuid,&ServerMsg::Glue(crate::glue::GlueView { dimension,zones,first }));
}

pub(crate) fn remove_glue(host: &mut dyn ServerHost, pos: Pos) -> Flow {
    let Some(player) = host.players().acting_player() else { return Flow::Continue };
    if !crate::glue::holding(host,player) { return Flow::Continue; }
    let dimension = player_dim(host,player);
    let mut s = lock();
    if !s.loaded {
        drop(s);
        tell_error(host, player.uuid(), error("save"));
        return Flow::Cancel;
    }
    if let Some(zones) = s.glued_boxes.get_mut(&dimension)
        && let Some(i) = zones.iter().rposition(|[a,b]| GlueBox::span(*a,*b).contains(pos)) {
        zones.remove(i);
        drop(s);
        if let Some(level) = host.level(&dimension) {
            crate::glue::effect(host, level, pos);
            let _ = level.play_sound(
                host,
                "minecraft:block.honey_block.break",
                [f64::from(pos[0]) + 0.5, f64::from(pos[1]) + 0.5, f64::from(pos[2]) + 0.5],
                SoundSource::Blocks,
                0.8,
                1.0,
            );
        }
        send_glue_view(host,player.uuid());
        return Flow::Cancel;
    }
    Flow::Continue
}

fn try_interact_vessel(
    host: &mut dyn ServerHost,
    player_uuid: u128,
    max_dist_limit: Option<f64>,
    held_id: &str,
) -> bool {
    let Some(player) = host.player(player_uuid) else { return false };
    let dim = player_dim(host, player);
    let Some((eye, look)) = crate::interact::player_eye_and_look(&*host, player) else {
        return false;
    };
    let default_reach = if player.game_mode(&*host).is_some_and(|m| m as i32 == 1) {
        5.0
    } else {
        4.5
    };
    let reach = max_dist_limit.map_or(default_reach, |d| d.min(default_reach));
    let sneaking = player.is_secondary_use_active(&*host).unwrap_or(false);

    let hit = {
        let s = lock();
        let candidates: Vec<(u64, &RigidContraption)> = s
            .vessels
            .values()
            .filter(|v| v.dimension == dim)
            .map(|v| (v.body.id, &v.body))
            .collect();
        crate::interact::raycast_vessel_blocks(&candidates, eye, look, reach)
    };
    let Some(hit) = hit else { return false };
    let Some(action) = crate::interact::classify_hit(&hit, held_id, sneaking) else {
        return false;
    };

    match action {
        crate::interact::VesselInteraction::Disassemble { vessel_id } => {
            if let Err(err) = disassemble_vessel(host, vessel_id, Some(player_uuid)) {
                tell_error(host, player_uuid, err);
            }
            true
        }
        crate::interact::VesselInteraction::CycleBurner { vessel_id } => {
            let mut snap_out = None;
            let mut world_pt = [0.0; 3];
            let mut heat_out = 0;
            {
                let mut s = lock();
                if let Some(v) = s.vessels.get_mut(&vessel_id) {
                    v.body.burner_heat = match v.body.burner_heat {
                        0 => 5,
                        1..=5 => 10,
                        6..=10 => 15,
                        _ => 0,
                    };
                    heat_out = v.body.burner_heat;
                    world_pt = v.body.local_to_world([
                        f64::from(hit.local[0]) + 0.5,
                        f64::from(hit.local[1]) + 0.5,
                        f64::from(hit.local[2]) + 0.5,
                    ]);
                    snap_out = Some(v.snapshot());
                }
            }
            if let Some(snap) = snap_out {
                if let Some(level) = host.level(&dim) {
                    let _ = level.play_sound(
                        host,
                        "minecraft:item.flintandsteel.use",
                        world_pt,
                        SoundSource::Blocks,
                        0.8,
                        1.0,
                    );
                }
                broadcast_msg(host, &ServerMsg::Snapshot(snap));
                let (_, variant) = burner_state_for_heat(heat_out);
                tell(host, player_uuid, &format!("Burner kapal #{vessel_id}: {heat_out}/15 ({variant})."));
                true
            } else {
                false
            }
        }
        crate::interact::VesselInteraction::MountTire { vessel_id, block_index, tire } => {
            let mut snap_out = None;
            let mut world_pt = [0.0; 3];
            {
                let mut s = lock();
                if let Some(v) = s.vessels.get_mut(&vessel_id)
                    && let Some(local) = v.body.blocks.get_mut(block_index).map(|cell| {
                        cell.tire = Some(tire);
                        cell.local
                    })
                {
                    world_pt = v.body.local_to_world([
                        f64::from(local[0]) + 0.5,
                        f64::from(local[1]) + 0.5,
                        f64::from(local[2]) + 0.5,
                    ]);
                    v.body.refresh_structure();
                    snap_out = Some(v.snapshot());
                }
            }
            if let Some(snap) = snap_out {
                if let Some(level) = host.level(&dim) {
                    let _ = level.play_sound(
                        host,
                        "minecraft:block.anvil.place",
                        world_pt,
                        SoundSource::Blocks,
                        0.4,
                        1.3,
                    );
                }
                broadcast_msg(host, &ServerMsg::Snapshot(snap));
                tell(host, player_uuid, &format!("Memasang {held_id} pada Wheel Mount kapal #{vessel_id}."));
                true
            } else {
                false
            }
        }
        crate::interact::VesselInteraction::TogglePilot { vessel_id, seat } => {
            let mut snaps = Vec::new();
            let mut pilot_vid = None;
            let mut msg = None;
            {
                let mut s = lock();
                let current = s.pilots.get(&player_uuid).copied();
                if current == Some(vessel_id) {
                    s.pilots.remove(&player_uuid);
                    if let Some(v) = s.vessels.get_mut(&vessel_id) {
                        v.pilot = None;
                        v.pilot_seat = None;
                        v.last_input = PilotInput::default();
                        snaps.push(v.snapshot());
                    }
                    pilot_vid = Some(0);
                    msg = Some("Keluar dari kendali kemudi.".to_owned());
                } else if s.vessels.get(&vessel_id).is_some_and(|v| v.pilot.is_none()) {
                    if let Some(old_id) = s.pilots.insert(player_uuid, vessel_id)
                        && let Some(old_v) = s.vessels.get_mut(&old_id)
                    {
                        old_v.pilot = None;
                        old_v.pilot_seat = None;
                        old_v.last_input = PilotInput::default();
                        snaps.push(old_v.snapshot());
                    }
                    if let Some(v) = s.vessels.get_mut(&vessel_id) {
                        v.pilot = Some(player_uuid);
                        v.pilot_seat = Some(seat);
                        snaps.push(v.snapshot());
                        pilot_vid = Some(vessel_id);
                        msg = Some(format!("Duduk mengendalikan kapal #{vessel_id}."));
                    }
                }
            }
            if let Some(vid) = pilot_vid {
                send_to_player(host, player_uuid, &ServerMsg::SetLocalPilot(vid));
            }
            for snap in snaps {
                broadcast_msg(host, &ServerMsg::Snapshot(snap));
            }
            if let Some(text) = msg {
                tell(host, player_uuid, &text);
            }
            pilot_vid.is_some()
        }
    }
}

pub(crate) fn right_click_item(
    host: &mut dyn ServerHost,
    event: &mut RightClickItemEvent<'_>,
) -> Flow {
    if event.click.hand != Hand::Main {
        return Flow::Continue;
    }
    let held_id = event.click.stack.item().id(&*host);
    let player_uuid = event.click.player;
    let at_block = host
        .player(player_uuid)
        .and_then(|p| host.level(&player_dim(host, p)))
        .and_then(|l| l.game_time(&*host))
        .is_some_and(|tick| {
            lock()
                .last_block_click
                .get(&player_uuid)
                .is_some_and(|&t| (0..=1).contains(&(tick - t)))
        });
    if !at_block && held_id != "simulated:honey_glue" && try_interact_vessel(host, player_uuid, None, &held_id) {
        *event.cancellation_result = InteractionResult::Consume;
        return Flow::Cancel;
    }
    if held_id != "simulated:creative_physics_staff" && held_id != "create:wrench" {
        return Flow::Continue;
    }
    let sneaking = host
        .player(player_uuid)
        .and_then(|p| p.is_secondary_use_active(&*host))
        .unwrap_or(false);
    if !sneaking {
        return Flow::Continue;
    }
    let active_vid = lock().pilots.get(&player_uuid).copied();
    if let Some(vid) = active_vid {
        if let Err(err) = disassemble_vessel(host, vid, Some(player_uuid)) { tell_error(host, player_uuid, err); }
        *event.cancellation_result = InteractionResult::Consume;
        return Flow::Cancel;
    }
    Flow::Continue
}

pub(crate) fn level_tick(host: &mut dyn ServerHost, level: mod_api::LevelRef) {
    if !WORLD_RUNNING.load(Ordering::Relaxed) {
        return;
    }
    let dimension = host.dimension();
    struct Moving {
        body: RigidContraption,
        previous: (Vec3, aeronautics_physics::Quat),
        input: PilotInput,
        telemetry: StepTelemetry,
        loaded: bool,
    }
    let mut moving: Vec<_> = lock()
        .vessels
        .values()
        .filter(|v| v.dimension == dimension)
        .map(|v| Moving {
            previous: (v.body.position, v.body.orientation),
            body: v.body.clone(),
            input: v.last_input,
            telemetry: v.telemetry,
            loaded: true,
        })
        .collect();
    if moving.is_empty() {
        return;
    }
    moving.sort_unstable_by_key(|v| v.body.id);
    let Some((bottom, height)) = level.height(&*host) else { return };
    let build_height = bottom..bottom.saturating_add(height);
    let terrain = std::cell::RefCell::new(HashMap::<Pos, Option<std::rc::Rc<[[f64; 6]]>>>::new());
    let empty: std::rc::Rc<[[f64; 6]]> = std::rc::Rc::from([]);

    let inputs: Vec<PilotInput> = moving.iter().map(|v| v.input).collect();
    let any_missing = std::cell::Cell::new(false);
    let telemetries = {
        let mut refs: Vec<&mut RigidContraption> =
            moving.iter_mut().map(|m| &mut m.body).collect();
        aeronautics_physics::step_vessels(&mut refs, &inputs, 0.05, &|pos| {
            if !build_height.contains(&pos[1]) {
                return empty.clone();
            }
            terrain
                .borrow_mut()
                .entry(pos)
                .or_insert_with(|| {
                    let state = level.block_state(&*host, pos)?;
                    let boxes =
                        level.block_shape(&*host, state, pos, mod_api::BlockShapeKind::Collision)?;
                    Some(boxes.into())
                })
                .clone()
                .unwrap_or_else(|| {
                    any_missing.set(true);
                    empty.clone()
                })
        })
    };
    if any_missing.get() {
        return;
    }
    for (m, t) in moving.iter_mut().zip(telemetries) {
        m.telemetry = t;
    }
    let tick = level.game_time(&*host).unwrap_or(0) as u64;
    for v in moving.into_iter().filter(|v| v.loaded) {
        crate::fx::tick_vessel_fx(host, level, &v.body, tick);
        let snap = {
            let mut s = lock();
            let Some(active) = s.vessels.get_mut(&v.body.id) else { continue };
            active.body = v.body;
            active.telemetry = v.telemetry;
            active.snapshot()
        };
        crate::entity_collision::server_pass(host, level, &snap, v.previous);
        broadcast_msg(host, &ServerMsg::Snapshot(snap));
    }
}

pub(crate) fn register_commands(commands: &mut Vec<GameCommand>) {
    for (usage, level) in USAGES {
        commands.push(if level == 0 {
            GameCommand::new(usage)
        } else {
            GameCommand::op(usage, level)
        });
    }
}

pub(crate) fn run_mod_command(
    host: &mut dyn ServerHost,
    source: &CommandSource,
    invocation: &CommandInvocation,
) -> Flow {
    if invocation.literals.first().map(String::as_str) != Some("aero") {
        return Flow::Continue;
    }
    let CommandSource::Player { player, .. } = source else {
        let _ = host
            .commands()
            .feedback(Text::literal("Jalankan /aero sebagai pemain."));
        return Flow::Cancel;
    };
    let uuid = player.uuid();
    let sub = invocation.literals.get(1).map(String::as_str).unwrap_or("help");
    let reply = match sub {
        "assemble" => {
            let dim = player_dim(host, *player);
            if let Some(pos) = player.entity().position(host) {
                let target = [
                    pos[0].floor() as i32,
                    (pos[1] - 1.0).floor() as i32,
                    pos[2].floor() as i32,
                ];
                match assemble_at(host, &dim, target, None) {
                    Ok((id, count)) => {
                        format!("Kendaraan #{id} dirakit ({count} blok)! Naik ke dek lalu tekan V / klik kursi/kemudi (/aero pilot) untuk mengemudi.")
                    }
                    Err(e) => { let _ = host.commands().feedback(e); return Flow::Cancel; },
                }
            } else {
                "Posisi pemain tidak terbaca.".to_owned()
            }
        }
        "land" => {
            let dim = player_dim(host, *player);
            let ppos = player.entity().position(host);
            let vid = find_land_vessel(uuid, &dim, ppos);
            match vid {
                Some(id) => match disassemble_vessel(host, id, Some(uuid)) {
                    Ok(c) => format!("Kendaraan #{id} mendarat ({c} blok)."),
                    Err(e) => { let _ = host.commands().feedback(e); return Flow::Cancel; },
                },
                None => "Tidak ada kendaraan aktif.".to_owned(),
            }
        }
        "pilot" => {
            toggle_pilot_nearest(host, uuid);
            String::new()
        }
        "status" => {
            let s = lock();
            if let Some(vid) = s.pilots.get(&uuid).copied()
                && let Some(v) = s.vessels.get(&vid)
            {
                let t = &v.telemetry;
                format!(
                    "Kapal #{vid}: {} blok | ALT {:.1}m | SPD {:.1} m/s | LIFT {:.2}x | Grounded={}",
                    v.body.blocks.len(),
                    t.altitude,
                    t.speed_mps,
                    t.lift_ratio,
                    t.grounded
                )
            } else {
                format!("Total kendaraan aktif di server: {}", s.vessels.len())
            }
        }
        _ => "Create Aeronautics: /aero assemble | /aero pilot | /aero land | /aero status".to_owned(),
    };
    if !reply.is_empty() {
        let _ = host.commands().feedback(Text::literal(reply));
    }
    Flow::Cancel
}

fn find_land_vessel(player_uuid: u128, dim: &str, player_pos: Option<Vec3>) -> Option<u64> {
    let s = lock();
    if let Some(&vid) = s.pilots.get(&player_uuid) {
        return Some(vid);
    }
    let ppos = player_pos?;
    s.vessels
        .values()
        .filter(|v| v.dimension == dim && v.pilot.is_none() && v_len(v_sub(ppos,v.body.position)) <= 14.)
        .min_by(|a, b| {
            v_len(v_sub(ppos, a.body.position)).total_cmp(&v_len(v_sub(ppos, b.body.position)))
        })
        .map(|v| v.body.id)
}

#[cfg(test)]
static TEST_STATE: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod transfer_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use aeronautics_physics::{MassProperties, RigidContraption};

    #[test]
    fn find_land_vessel_for_non_pilot_does_not_deadlock() {
        let _guard = TEST_STATE.lock().unwrap_or_else(PoisonError::into_inner);
        clear();
        let body = RigidContraption {
            id: 42,
            position: [10.0, 70.0, -5.0],
            velocity: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            angular_velocity: [0.0; 3],
            throttle: 0.0,
            burner_heat: 0,
            engine_rpm: 0.0,
            blocks: Vec::new(),
            mass: MassProperties::default(),
            balloons: Vec::new(),
            grounded: false,
            surface_indices: Vec::new(),
            propeller_angle: 0.0,
            wheel_visuals: Vec::new(),
        };
        lock().vessels.insert(
            42,
            ActiveVessel {
                dimension: "minecraft:overworld".to_owned(),
                body,
                cargo: Vec::new(),
                glue: Vec::new(),
                super_glue: Vec::new(),
                telemetry: StepTelemetry::default(),
                pilot: None,
                pilot_seat: None,
                last_input: PilotInput::default(),
            },
        );
        let found = find_land_vessel(999, "minecraft:overworld", Some([12.0, 70.0, -4.0]));
        assert_eq!(found, Some(42));
        clear();
    }

    #[test]
    fn world_running_flag_tracks_freeze_and_resets_on_clear() {
        let _guard = TEST_STATE.lock().unwrap_or_else(PoisonError::into_inner);
        clear();
        assert!(WORLD_RUNNING.load(Ordering::Relaxed));
        set_world_running(false);
        assert!(!WORLD_RUNNING.load(Ordering::Relaxed));
        clear();
        assert!(WORLD_RUNNING.load(Ordering::Relaxed));
    }
}
