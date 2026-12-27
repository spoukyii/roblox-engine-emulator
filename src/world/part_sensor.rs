//! ControllerPartSensor (https://create.roblox.com/docs/reference/engine/classes/ControllerPartSensor): "outputs data about another
//! BasePart based on Humanoid floor and ladder detection logic". A ControllerManager works its sensor's outputs out from where the
//! parts are before each step ([`refresh`]). For a script that reads one they are only worked out again when the sensor's own
//! inputs changed since the last time ([`on_read`]). With UpdateType Manual "the output properties will never change. Instead, you
//! can write your own scripts to set the output properties as you like". UpdateType is not one of those inputs: a sensor that was
//! worked out before it went Manual keeps what a script wrote once it is OnRead again, and one that never was looks then
//! (recordings parity-server/docs_sensor_update_type/2026-12-17-111012-60e89f and physics-probes/eng-phys/sensor_reads/2026-12-17-094229-780965).
//!
//! A floor sensor casts its parent part's footprint down the world, at most SearchDistance from its bottom. A ladder sensor
//! casts rays along its parent's forward vector and senses a TrussPart, or rungs with openings under them ([`rungs`]). The reference
//! gives neither the rays nor the spacing; they are measured. With nothing sensed, HitNormal is the world's up (Studio 0.751).
use std::hash::{Hash, Hasher};
use glam::{Affine3A, Vec3};
use rustc_hash::FxHasher;
use crate::{Engine, InstanceId, Value};
use super::{frame, joints, query, world_cframe, world_root_of};

#[doc(hidden)]
pub use r_engine_kinds::world::part_sensor::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::part_sensor::in_engine;
use in_kinds::Inputs;
pub(crate) use in_engine::Names;

/// A ladder sensor's rays: how many share the part's height, the height over its centre (studs) that they are counted from, the lowest
/// one, and the highest place one may be at, as a share of the part's height and in studs.
const HEIGHT_RAYS: f32 = 21.0;
const RAY_ORIGIN: f32 = 0.3;
const LOWEST_RAY: i32 = -20;
const TOP: f32 = 0.4;
const HIGHEST: f32 = 2.75;
/// How many SearchDistances from its part's centre a ladder sensor's rays reach, whatever the part's size (Studio 0.751, recording
/// physics-probes/eng-phys/sensor_ladder_reach/2026-12-17-084917-f623fc: five sizes and four distances, to 0.05 studs).
const REACH: f32 = 1.5;
/// The highest ray that may be the first to meet a hold that is no truss, and how many must pass under a single hold.
const HIGHEST_FIRST_RAY: i32 = -4;
const OPEN_RAYS: i32 = 3;
/// The highest place (studs from the centre) another hold may start at, and the lowest one that the top of a hold may be at.
const HIGHEST_HOLD: f32 = 1.1;
const DEEPEST_HOLD: f32 = -2.9;

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Sensed {
    #[doc(hidden)]
    pub part: InstanceId,
    #[doc(hidden)]
    pub point: Vec3,
    #[doc(hidden)]
    pub normal: Vec3,
}

fn inputs(engine: &Engine, names: &Names, sensor: InstanceId) -> Inputs {
    let r = &engine.reflection;
    let state = engine.state.borrow();
    let distance = match state.dom.raw_get(sensor, names.distance) {
        Some(Value::Number(n)) if n.is_finite() => n.max(0.0) as f32,
        _ => 0.0,
    };
    let mode = state.dom.raw_get(sensor, names.mode).and_then(Value::as_enum);
    let Some(part) = state.dom.parent_of(sensor).filter(|&part| r.class(state.dom.at(part).class).is_a(names.part)) else {
        return Inputs { part: None, world: None, at: Affine3A::IDENTITY, half: Vec3::ZERO, distance, mode, group: 0 };
    };
    let group = match state.dom.raw_get(part, names.group) {
        Some(Value::String(group)) => {
            let mut hasher = FxHasher::default();
            group.as_bytes().hash(&mut hasher);
            hasher.finish()
        }
        _ => 0,
    };
    Inputs { part: Some(part), world: world_root_of(&state, r, names.world, part), at: world_cframe(&state, engine, part),
        half: state.dom.raw_get(part, names.size).and_then(frame::vector_of).map_or(Vec3::ONE, |size| size * 0.5), distance, mode, group }
}

fn work_out(engine: &Engine, names: &Names, sensor: InstanceId, from: Inputs) {
    store(engine, names, sensor, sense(engine, names, from));
    names.worked.borrow_mut().insert(sensor, from);
}

/// The outputs as a script reads them. Studio 0.751 (recording physics-probes/eng-phys/sensor_reads/2026-12-17-094229-780965, three
/// sessions) works them out again only after SearchDistance or SensorMode took another value, the sensor's part moved, or UpdateType
/// went back to OnRead: a floor made, moved or destroyed under a sensor that has been read is not noticed, whatever frames pass.
/// That another parent, size or CollisionGroup of its part counts as well is r-engine's own.
#[doc(hidden)]
pub fn on_read(engine: &Engine, names: &Names, sensor: InstanceId) {
    let manual = engine.state.borrow().dom.raw_get(sensor, names.update).and_then(Value::as_enum) == Some(names.manual);
    if manual { return; }
    let now = inputs(engine, names, sensor);
    if names.worked.borrow().get(&sensor) == Some(&now) { return; }
    work_out(engine, names, sensor, now);
}

/// The server takes an unread sensor's first sample before a step. On the client it waits for a reader
/// (Studio 0.751, studio_physics_sensor_reads). A controller refreshes its own sensor on either side.
#[doc(hidden)]
pub fn before_step(engine: &Engine, names: &Names) {
    let count = engine.state.borrow().dom.tracked_count(names.sensor);
    if count == 0 { return; }
    let mut fresh = names.fresh.borrow_mut();
    fresh.clear();
    {
        let state = engine.state.borrow();
        let worked = names.worked.borrow();
        if engine.options.server() && let Some(slots) = state.dom.tracked_slots(names.sensor) {
            fresh.extend(slots.iter().filter_map(|&slot| state.dom.id_at_slot(slot)).filter(|sensor| !worked.contains_key(sensor)));
        }
    }
    for &sensor in fresh.iter() { on_read(engine, names, sensor); }
    let mut worked = names.worked.borrow_mut();
    if worked.len() > count * 2 + 16 {
        let state = engine.state.borrow();
        worked.retain(|&sensor, _| state.dom.get(sensor).is_some());
    }
}

/// What the sensor's outputs say, worked out first unless its UpdateType is Manual.
#[doc(hidden)]
pub fn refresh(engine: &Engine, names: &Names, sensor: InstanceId) -> Option<Sensed> {
    let manual = engine.state.borrow().dom.raw_get(sensor, names.update).and_then(Value::as_enum) == Some(names.manual);
    if !manual { work_out(engine, names, sensor, inputs(engine, names, sensor)); }
    let state = engine.state.borrow();
    let part = state.dom.raw_get(sensor, names.sensed_part).and_then(Value::as_instance).filter(|&part| state.dom.get(part).is_some())?;
    let normal = state.dom.raw_get(sensor, names.hit_normal).and_then(frame::vector_of)?;
    Some(Sensed { part, point: frame::affine_of(state.dom.raw_get(sensor, names.hit_frame)).translation.into(), normal: normal.try_normalize()? })
}

fn store(engine: &Engine, names: &Names, sensor: InstanceId, sensed: Option<Sensed>) {
    let mut state = engine.state.borrow_mut();
    let material = sensed.and_then(|hit| state.dom.raw_get(hit.part, names.material).and_then(Value::as_enum)).unwrap_or(names.air);
    let values = [sensed.map_or(Value::Nil, |hit| Value::Instance(hit.part)),
        frame::cframe_value(&Affine3A::from_translation(sensed.map_or(Vec3::ZERO, |hit| hit.point))),
        frame::vector_value(sensed.map_or(Vec3::Y, |hit| hit.normal)), Value::EnumItem(material)];
    let hooks = engine.hooks.borrow();
    for (name, value) in names.outputs().into_iter().zip(values) {
        crate::instance::raw_set(&mut state, &engine.reflection, &hooks, sensor, name, value);
    }
}

/// A ground controller without an assigned sensor samples the classic rays itself. Studio 0.751,
/// studio_physics_ground_reach: at offset 2 a two-stud root acquires the floor to 3.2 studs below
/// its bottom, and keeps it to 4 studs. At ±105 studs/s it also finds a floor 4.3 below, at ±99 it misses.
#[doc(hidden)]
pub fn ground_below(engine: &Engine, names: &Names, part: InstanceId, offset: f32, standing: bool) -> Option<Sensed> {
    let from = {
        let state = engine.state.borrow();
        let world = world_root_of(&state, &engine.reflection, names.world, part)?;
        let at = world_cframe(&state, engine, part);
        let half = state.dom.raw_get(part, names.size).and_then(frame::vector_of)? * 0.5;
        let speed = state.gravity.bodies.get(&part).map_or(0.0, |(v, _)| v.y.abs());
        let reach = if standing { 1.8 } else { 1.4 };
        let distance = offset * reach + 0.6 * half.y + if speed > 50.0 * offset { 0.02 * speed } else { 0.0 };
        Inputs { part: Some(part), world: Some(world), at, half, distance, mode: names.classic_floor, group: 0 }
    };
    sense(engine, names, from)
}

fn sense(engine: &Engine, names: &Names, from: Inputs) -> Option<Sensed> {
    let Inputs { part, world, at, half, distance, mode, .. } = from;
    let (part, world) = (part?, world?);
    let mut filter = names.filter.borrow_mut();
    let group = {
        let mut state = engine.state.borrow_mut();
        filter.leave_out(&joints::assembly_parts(&mut state, &engine.reflection, part));
        match state.dom.raw_get(part, names.group) {
            Some(Value::String(group)) => group.clone(),
            _ => "Default".into(),
        }
    };
    filter.collide_as(engine, world, group.as_bytes());
    let cast = |origin: Vec3, direction: Vec3| query::probe_ray(engine, world, &filter, origin, direction);
    if mode.is_some() && names.ladder.contains(&mode) {
        rungs(&at, half, distance, cast, |part| names.truss.is_some() && names.truss == engine.state.borrow().dom.get(part).map(|part| part.class))
    } else if mode.is_some() && mode == names.classic_floor {
        classic_floor(&at, half, distance, cast)
    } else {
        query::probe_floor(engine, world, &filter, &at, half, distance)
    }.map(|hit| Sensed { part: hit.part, point: hit.position, normal: hit.normal })
}

/// The share of its part's box that a ClassicFloor sensor's rays start at the bottom of.
const CLASSIC: f32 = 0.8;

/// ClassicFloor takes the first eligible centreline hit, then tries the corners if necessary.
/// The two outer centreline rays contribute normals but cannot select a floor on their own
/// (Studio 0.751, studio_physics_sensor_classic and staggered posts with one tilted by 15 degrees).
fn classic_floor(at: &Affine3A, half: Vec3, distance: f32, cast: impl Fn(Vec3, Vec3) -> Option<query::Hit>) -> Option<query::Hit> {
    let under = half_height(&at.matrix3.into(), half, Vec3::Y);
    let back = Vec3::from(at.matrix3.z_axis).with_y(0.0).normalize_or(Vec3::Z);
    let (right, from) = (Vec3::Y.cross(back), Vec3::from(at.translation) - Vec3::Y * (under * CLASSIC));
    let mut normal = Vec3::ZERO;
    let mut sample = |x: f32, z: f32| {
        let origin = from + (right * (x * half.x) + back * (z * half.z)) * CLASSIC;
        let hit = cast(origin, Vec3::NEG_Y * distance)?;
        if hit.normal.y <= 0.0 || hit.distance <= 1e-3 || hit.distance >= distance - 1e-3 { return None; }
        normal += hit.normal;
        Some(hit)
    };
    let mut first = None;
    for z in [0.0_f32, 1.0, -1.0, 2.0, -2.0] {
        let hit = sample(0.0, z);
        if z.abs() <= 1.0 { first = first.or(hit); }
    }
    if first.is_none() {
        for (x, z) in [(-1.0, 1.0), (1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)] {
            first = first.or(sample(x, z));
        }
    }
    first.map(|hit| query::Hit { normal: normal.normalize(), ..hit })
}

/// How far a part's bottom is taken to be under its centre: half its size along whichever of its axes is nearest `up`.
#[doc(hidden)]
pub fn half_height(rot: &glam::Mat3, half: Vec3, up: Vec3) -> f32 {
    let along = rot.transpose() * up;
    half[along.abs().max_position()]
}

/// "It currently always senses along the forward vector of its parent BasePart": from the lowest ray up, what neighbouring rays meet is
/// a hold. The lowest hold is a ladder at once when it is a truss. Two holds are one with any opening between them, and so is a single
/// hold with openings under and over it, but for a hold too far up or down; the hit is then the highest place met.
/// LadderSearchHeight and LadderSearchOffset change nothing. Studio 0.751, recordings physics-probes/eng-phys/fit_ladders/2026-12-17-070010-bcacd6
/// and sensor_ladder_extent/2026-12-17-060246-644db4: this gives all of their 750 places. The normal reported is the way back
/// along the rays, not the surface's own, and a part turned from a truss or from rungs finds them while its rays meet them
/// (ladder_turn/2026-12-17-101753-352ea5: turned 0 to 24 degrees, and trusses of other widths and distances).
fn rungs(at: &Affine3A, half: Vec3, distance: f32, cast: impl Fn(Vec3, Vec3) -> Option<query::Hit>, truss: impl Fn(InstanceId) -> bool) -> Option<query::Hit> {
    let forward = (-Vec3::from(at.matrix3.z_axis)).with_y(0.0).try_normalize()?;
    let cast = |origin: Vec3, direction: Vec3| cast(origin, direction)
        .filter(|hit| hit.normal.y.abs() <= 0.5).map(|hit| query::Hit { normal: -forward, ..hit });
    let origin = Vec3::from(at.translation);
    let spacing = half.y * 2.0 / HEIGHT_RAYS;
    if spacing <= 0.0 { return None; }
    let top = (((half.y * 2.0 * TOP).min(HIGHEST) - RAY_ORIGIN) / spacing).floor() as i32;
    let mut highest: Option<(i32, f32, query::Hit)> = None;
    let (mut alone, mut open, mut climbable) = (true, false, false);
    for ray in LOWEST_RAY..=top {
        let height = RAY_ORIGIN + ray as f32 * spacing;
        let hit = cast(origin + Vec3::Y * height, forward * (distance * REACH));
        match (hit, highest) {
            (None, Some((below, reached, _))) if below == ray - 1 => climbable |= alone && open && reached >= DEEPEST_HOLD,
            (None, _) => {}
            (Some(hit), below) => {
                match below {
                    None if truss(hit.part) => return Some(hit).filter(|_| height <= HIGHEST_HOLD),
                    None if ray > HIGHEST_FIRST_RAY => return None,
                    None => open = ray - LOWEST_RAY >= OPEN_RAYS,
                    Some((last, ..)) if last < ray - 1 => (alone, open) = (false, height <= HIGHEST_HOLD),
                    Some(_) => {}
                }
                climbable |= !alone && open && height >= DEEPEST_HOLD;
                highest = Some((ray, height, hit));
            }
        }
    }
    highest.filter(|_| climbable).map(|(.., hit)| hit)
}
