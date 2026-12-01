//! Honey Glue selection and nearby outlines. Only the server owns glue; the
//! client draws its last nearby selection and updates the second corner locally.
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::net::{ACTION_GLUE_VIEW, PAYLOAD_ID, PilotPacket};
use aeronautics_physics::{PilotInput, Pos};
use create_kinetics::rules::super_glue::GlueBox;
use mod_api::{
    ClientHost, EquipmentSlot, Host, LevelRef, ParticleKey, ParticleOptions, PayloadBytes,
    PayloadId, PlayerRef, ServerHost, SubmitCustomGeometryEvent, WorldDepth, WorldLine,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlueView {
    pub dimension: String,
    pub zones: Vec<[Pos; 2]>,
    pub first: Option<Pos>,
}

static VIEW: Mutex<Option<GlueView>> = Mutex::new(None);
static REFRESH: AtomicU8 = AtomicU8::new(0);
static DUST: OnceLock<ParticleKey> = OnceLock::new();

pub fn register(r: &mut dyn mod_api::Registrar) {
    let _ = DUST.set(r.particle_key("minecraft:dust"));
}

pub fn effect(host: &mut dyn ServerHost, level: LevelRef, pos: Pos) {
    if let Some(&key) = DUST.get() {
        let dust = ParticleOptions::dust(key, [1., 0.7, 0.12], 0.8);
        level.send_particles(
            host,
            &dust,
            None,
            pos.map(|n| f64::from(n) + 0.5),
            [0.45; 3],
            0.02,
            14,
        );
    }
}

pub fn holding(host: &dyn Host, player: PlayerRef) -> bool {
    host.living(player.entity())
        .and_then(|p| p.equipment(host, EquipmentSlot::MainHand))
        .is_some_and(|s| s.item().id(host) == "simulated:honey_glue")
}

pub fn update(view: Option<GlueView>) {
    *VIEW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = view;
}

pub fn tick(host: &mut dyn ClientHost) {
    if !host.local_player().is_some_and(|p| holding(host, p)) {
        if REFRESH.swap(0, Ordering::Relaxed) != 0 {
            update(None);
        }
        return;
    }
    let remaining = REFRESH.load(Ordering::Relaxed);
    if remaining <= 1 {
        let packet = PilotPacket {
            vessel_id: 0,
            input: PilotInput::default(),
            action: ACTION_GLUE_VIEW,
        };
        let _ = host.send_payload_to_server(
            &PayloadId(PAYLOAD_ID.to_owned()),
            PayloadBytes(packet.encode()),
        );
        REFRESH.store(12, Ordering::Relaxed);
    } else {
        REFRESH.store(remaining - 1, Ordering::Relaxed);
    }
}

fn outline(zone: GlueBox, color: u32, lines: &mut Vec<WorldLine>) {
    // Offset the edges slightly from the block faces to avoid depth fighting.
    let lo = zone.min.map(|n| f64::from(n) - 0.006);
    let hi = zone.max.map(|n| f64::from(n) + 1.006);
    for axis in 0..3 {
        let (a, b) = ((axis + 1) % 3, (axis + 2) % 3);
        for x in [lo[a], hi[a]] {
            for y in [lo[b], hi[b]] {
                let mut start = lo;
                start[a] = x;
                start[b] = y;
                let mut end = start;
                end[axis] = hi[axis];
                lines.push(WorldLine::new(start, end, color, 2., WorldDepth::Tested));
            }
        }
    }
}

pub fn draw(host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
    let guard = VIEW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(view) = guard.as_ref().filter(|v| v.dimension == host.dimension()) else {
        return;
    };
    let mut lines = Vec::with_capacity(12 * (1 + view.zones.len()));
    for [a, b] in &view.zones {
        outline(GlueBox::span(*a, *b), 0xC070F090, &mut lines);
    }
    if let Some(first) = view.first {
        let end = match host.crosshair_target() {
            Some(mod_api::CrosshairTarget::Block { pos, .. }) => [pos.x, pos.y, pos.z],
            _ => first,
        };
        outline(GlueBox::span(first, end), 0xE8FFD257, &mut lines);
    }
    let _ = event.draw.lines(&lines);
}
