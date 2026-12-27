//! ControllerManager and the controllers it moves its RootPart with: GroundController, AirController, ClimbController and
//! SwimController (https://create.roblox.com/docs/reference/engine/classes/ControllerManager and beside it). Before each step the
//! manager's properties and its sensor (world/part_sensor.rs) are read once ([`before_step`]); each physical interval then gets
//! rows that bring the root's velocity to what they ask for, with at most the forces and torques they name.
//!
//! The reference gives each controller's goal, speeds and limits, not how quickly it closes in on its goal. The pace a turn closes
//! in at is measured in Studio ([`approach`]); that a root under its GroundOffset rises at [`RISE`] of what is missing each
//! second is r-engine's own.
use std::{cell::RefCell, rc::Rc};
use glam::{Mat3, Vec3};
use crate::{ClassId, Engine, InstanceId, NameId, State, Value, lua::convert};
use crate::world::{frame, part_sensor, world_cframe, world_root_of};
use super::contact::Material;
use super::rows::{self, BodyId, Connection, Jacobian, Row, Source, Step};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::controllers::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::physics::controllers::in_engine;
pub(crate) mod in_motion;
use in_kinds::{Kind, Turn};
pub(crate) use in_engine::{Registry, Shared};
use in_engine::{Control, Drive, Names, Surface};
use crate::world::physics::controllers::in_motion::DriveInMotion as _;

/// A root below its offset rises by up to 0.04163 stud per fine tick, without gaining upward speed.
const RISE: f32 = 10.0;

/// The share of its GroundOffset a root comes to rest at.
const REST: f32 = 0.99;

/// How a root on the ground turns and comes upright, how one in the air turns and comes upright, and how a swimming one pitches and
/// rolls (Studio 0.751, recordings physics-probes/eng-phys/fit_turns/2026-12-17-071030-9ab69a and
/// fit_balance/2026-12-17-071030-17a653: these springs give every recorded step that no limit holds to 0.001 radians a second).
const GROUND_TURN: Pace = Pace { frequency: 50.0, foresees: 1.0, tips: false };
const GROUND_BALANCE: Pace = Pace { tips: true, ..GROUND_TURN };
const AIR_TURN: Pace = Pace { frequency: 20.0, foresees: 1.0, tips: false };
const AIR_BALANCE: Pace = Pace { foresees: -1.0, ..AIR_TURN };
// Studio 0.751: with a 20 degree lean, a climber went from 3.642 to 6.516, 5.569 and 3.738 rad/s.
// At 45 degrees the whole sequence scaled by 45/20 until the angular speed cap intervened.
const CLIMB_BALANCE: Pace = Pace { frequency: 40.0, ..AIR_BALANCE };
const SWIM: Pace = Pace { frequency: 10.0, foresees: -1.0, tips: false };

struct Props<'a> { state: &'a State, id: InstanceId }

impl Props<'_> {
    fn number(&self, name: NameId) -> f32 {
        match self.state.dom.raw_get(self.id, name) {
            Some(Value::Number(n)) if !n.is_nan() => *n as f32,
            _ => 0.0,
        }
    }
    fn limit(&self, name: NameId) -> f32 { self.number(name).max(0.0) }
    fn on(&self, name: NameId) -> bool { self.state.dom.boolean(self.id, name) == Some(true) }
    fn vector(&self, name: NameId) -> Vec3 { self.state.dom.raw_get(self.id, name).and_then(frame::vector_of).filter(|v| v.is_finite()).unwrap_or(Vec3::ZERO) }
}

fn reference(state: &State, id: InstanceId, name: NameId) -> Option<InstanceId> {
    state.dom.raw_get(id, name).and_then(Value::as_instance).filter(|&target| state.dom.get(target).is_some())
}

struct Controllers {
    registry: Shared,
    /// The roots standing on a body that can move, and that body
    links: Vec<(BodyId, BodyId)>,
}

/// The controller `manager` activates and the root it drives. "It does not guarantee that the specified ControllerBase is, in fact,
/// active": one outside the manager or the root's world, or on an anchored root, is not.
fn activated(state: &State, names: &Names, manager: InstanceId) -> Option<(InstanceId, Kind, InstanceId)> {
    let root = reference(state, manager, names.root_part)?;
    let controller = reference(state, manager, names.active_controller)?;
    let kind = names.kind(state.dom.at(controller).class)?;
    let world = world_root_of(state, &names.r, names.world, root)?;
    (state.dom.parent_of(controller) == Some(manager) && state.dom.boolean(root, names.anchored) != Some(true)
        && world_root_of(state, &names.r, names.world, manager) == Some(world)).then_some((controller, kind, root))
}

fn sensed(engine: &Engine, names: &Names, manager: InstanceId, root: InstanceId, controller: InstanceId, kind: Kind, previous: &[Drive]) -> Option<part_sensor::Sensed> {
    let name = if kind == Kind::Climb { names.climb_sensor } else { names.ground_sensor };
    let assigned = reference(&engine.state.borrow(), manager, name);
    if let Some(sensor) = assigned {
        if engine.state.borrow().dom.at(sensor).class != names.sensor.class() { return None; }
        return part_sensor::refresh(engine, &names.sensor, sensor);
    }
    if kind != Kind::Ground { return None; }
    let (offset, standing) = {
        let state = engine.state.borrow();
        let offset = Props { state: &state, id: controller }.limit(names.offset);
        let standing = previous.iter().any(|drive| drive.manager == manager && drive.root == root
            && matches!(drive.control, Control::Ground { surface, .. } if state.dom.get(surface.part).is_some()));
        (offset, standing)
    };
    part_sensor::ground_below(engine, &names.sensor, root, offset, standing)
}

/// Reads every manager's properties and sensor for the coming step, and wakes a root whose orders changed.
pub(super) fn before_step(engine: &Engine) {
    let Some(shared) = engine.state.borrow().physics.as_ref().and_then(|scene| scene.controllers.clone()) else { return };
    let sensor = shared.borrow().names.sensor.clone();
    part_sensor::before_step(engine, &sensor);
    if shared.borrow().drives.is_empty() && engine.state.borrow().dom.tracked_count(shared.borrow().names.manager) == 0 { return; }
    let mut registry = shared.borrow_mut();
    let Registry { names, managers, drives, previous, kept } = &mut *registry;
    std::mem::swap(drives, previous);
    drives.clear();
    managers.clear();
    {
        let state = engine.state.borrow();
        if let Some(slots) = state.dom.tracked_slots(names.manager) { managers.extend(slots.iter().filter_map(|&slot| state.dom.id_at_slot(slot))); }
    }
    for &manager in managers.iter() {
        let Some((controller, kind, root)) = activated(&engine.state.borrow(), names, manager) else { continue };
        // An AirController that has been active reads Active true from then on: with another controller or none active, with no
        // RootPart, and out of its manager (Studio 0.751, recording physics-probes/eng-phys/controller_rules/2026-12-17-085533-b4473f;
        // a GroundController's and a SwimController's go back to false there).
        if kind == Kind::Air && !kept.contains(&controller) { kept.push(controller); }
        let surface = if matches!(kind, Kind::Ground | Kind::Climb) {
            let Some(hit) = sensed(engine, names, manager, root, controller, kind, previous) else { continue };
            let at = world_cframe(&engine.state.borrow(), engine, hit.part).inverse();
            Some((hit, Surface { part: hit.part, point: at.transform_point3(hit.point), normal: at.transform_vector3(hit.normal) }))
        } else { None };
        let state = engine.state.borrow();
        drives.push(read(&state, names, manager, controller, kind, root, surface));
    }
    let mut state = engine.state.borrow_mut();
    for drive in drives.iter() {
        // (a new FacingDirection doesn't wake a root at rest in the air: recording
        // physics-probes/eng-phys/controller_turns/2026-12-17-060246-8fd99c; nor does an AirController that starts with one, and a
        // root that is turning goes on to it when MovingDirection is cleared: controller_rules/2026-12-17-085533-b4473f)
        let air = matches!(drive.control, Control::Air { .. });
        let same = |before: &Drive| *before == if air { Drive { facing: before.facing, ..*drive } } else { *drive };
        let begins = air && !previous.iter().any(|before| before.root == drive.root);
        if drive.velocity != Vec3::ZERO || !begins && !previous.iter().any(same) { rows::wake(&mut state, drive.root); }
    }
    if !kept.is_empty() { kept.retain(|&controller| state.dom.get(controller).is_some()); }
    for drive in previous.iter() {
        if !drives.iter().any(|now| now.root == drive.root) { rows::wake(&mut state, drive.root); }
    }
}

fn read(state: &State, names: &Names, manager: InstanceId, controller: InstanceId, kind: Kind, root: InstanceId, surface: Option<(part_sensor::Sensed, Surface)>) -> Drive {
    let (m, c) = (Props { state, id: manager }, Props { state, id: controller });
    let speed = m.number(names.move_speed) * c.number(names.move_factor);
    let turning = m.limit(names.turn_speed);
    let rigid = c.on(names.rigid);
    let balance = || if rigid { Turn::RIGID } else { Turn { speed: c.limit(names.balance_speed), torque: c.limit(names.balance_torque) } };
    let control = match (kind, surface) {
        (Kind::Ground, Some((hit, surface))) => {
            let rate = |name| { let time = c.number(name); if time > 0.0 { speed.abs() / time } else { f32::INFINITY } };
            let walker = Material::from_properties([0.0, c.limit(names.friction), 0.0, c.limit(names.friction_weight), 0.0, 0.0]);
            let floor = state.gravity.setup.as_ref().map_or(walker, |setup| Material::from_properties(crate::world::gravity::physical_properties(state, setup, hit.part)));
            let world = world_root_of(state, &names.r, names.world, root);
            let gravity = world.map_or(0.0, |id| Props { state, id }.limit(names.gravity));
            Control::Ground { surface, offset: c.number(names.offset), half: Props { state, id: root }.vector(names.size) * 0.5, gain: rate(names.accelerate), loss: rate(names.decelerate),
                friction: walker.combine(floor).0, gravity, balance: balance(), turn: turning * c.limit(names.turn_factor) }
        }
        (Kind::Climb, Some((_, surface))) => Control::Climb { surface, force: c.limit(names.move_force), balance: balance() },
        (Kind::Swim, _) => {
            let turn = |torque, factor| if rigid { Turn::RIGID } else { Turn { speed: turning * c.limit(factor), torque: c.limit(torque) } };
            Control::Swim { pitch: turn(names.pitch_torque, names.pitch_factor), roll: turn(names.roll_torque, names.roll_factor) }
        }
        _ => Control::Air { force: c.limit(names.move_force), coast: c.on(names.keep_linear), balance: balance(),
            turn: Turn { speed: turning * c.limit(names.turn_factor), torque: c.limit(names.turn_torque) }, spin: c.on(names.keep_angular) },
    };
    Drive { manager, root, up: m.vector(names.up).try_normalize().unwrap_or(Vec3::Y), velocity: m.vector(names.moving).clamp_length_max(1.0) * speed,
        facing: m.vector(names.facing).try_normalize(), control }
}

/// The driven assembly at the start of an interval.
pub(crate) struct Body {
    id: BodyId,
    rot: Mat3,
    position: Vec3,
    linear: Vec3,
    spin: Vec3,
    mass: f32,
    dt: f32,
}

/// How a turn closes in on its goal: as a critically damped spring of this many radians a second, worked out in 240 Hz ticks. The
/// ticks of one step count the angle left down as the root turns; where the recordings show it counted up instead, `foresees` is -1.
/// With `tips` the distance between the tips of the two directions closes instead of their angle, and the limits hold for how fast and
/// how hard that changes.
#[derive(Clone, Copy)]
pub(crate) struct Pace { frequency: f32, foresees: f32, tips: bool }

/// The angular speed, of a body turning at `now` towards its goal `angle` away, that the coming interval asks for: at most
/// `turn.speed`, and one that closes it at once when that has no limit.
fn approach(angle: f32, now: f32, turn: Turn, pace: Pace, dt: f32) -> f32 {
    if turn.speed == f32::INFINITY { return angle / dt; }
    let Pace { frequency, foresees, .. } = pace;
    let ticks = (dt * 240.0).round().max(1.0);
    let h = dt / ticks;
    let (mut left, mut speed) = (angle, now);
    for _ in 0..ticks as u32 {
        let gain = frequency * (frequency * left - 2.0 * speed);
        left -= foresees * h * speed;
        speed += h * gain;
    }
    speed.clamp(-turn.speed, turn.speed)
}

fn angular(body: &Body, axis: Vec3, speed: f32, torque: f32) -> Row {
    let cap = torque * body.dt;
    Row::single(body.id, Jacobian { linear: Vec3::ZERO, angular: axis }, speed, [-cap, cap])
}

impl Body {
    fn push(&self, rows: &mut Vec<Row>, row: Row) {
        if row.max_impulse > 0.0 && row.target.is_finite() { rows.push(row); }
    }

    /// Turns the root so that `from` comes to lie along `to`, both unit vectors, the shortest way.
    fn align(&self, step: &Step<'_>, rows: &mut Vec<Row>, from: Vec3, to: Vec3, turn: Turn, pace: Pace) {
        let cross = from.cross(to);
        let side = from.any_orthonormal_vector();
        let axis = cross.try_normalize().unwrap_or(side);
        let angle = cross.length().atan2(from.dot(to));
        let (left, lean) = if pace.tips && turn.speed.is_finite() { (2.0 * (angle * 0.5).sin(), axis * (angle * 0.5).cos()) } else { (angle, axis) };
        let speed = approach(left, self.spin.dot(lean), turn, pace, self.dt);
        let first = rows.len();
        self.push(rows, angular(self, lean, speed, turn.torque));
        self.push(rows, angular(self, axis.cross(to), 0.0, turn.torque));
        if turn.torque.is_finite() && rows.len() - first == 2 { step.limit_magnitude(rows, first, turn.torque * self.dt); }
    }

    /// Turns the root about `axis` so that `from` comes to face as `to` does.
    fn turn(&self, rows: &mut Vec<Row>, axis: Vec3, from: Vec3, to: Vec3, turn: Turn, pace: Pace) {
        let (Some(from), Some(to)) = (from.reject_from_normalized(axis).try_normalize(), to.reject_from_normalized(axis).try_normalize()) else { return };
        let angle = axis.dot(from.cross(to)).atan2(from.dot(to));
        self.push(rows, angular(self, axis, approach(angle, self.spin.dot(axis), turn, pace, self.dt), turn.torque));
    }

    /// Drives the centre's velocity along `axes` to `target`, with at most `force` in all.
    fn push_along(&self, step: &Step<'_>, rows: &mut Vec<Row>, axes: &[Vec3], target: Vec3, force: f32) {
        let first = rows.len();
        let cap = force * self.dt;
        for &axis in axes {
            self.push(rows, Row::single(self.id, Jacobian { linear: axis, angular: Vec3::ZERO }, axis.dot(target), [-cap, cap]));
        }
        if force.is_finite() && rows.len() - first > 1 { step.limit_magnitude(rows, first, cap); }
    }
}

impl Source for Controllers {
    fn active(&self) -> bool { !self.registry.borrow().drives.is_empty() }

    fn connections(&mut self, step: &Step<'_>, out: &mut Vec<Connection>) {
        out.extend(self.registry.borrow().drives.iter().filter_map(|drive| {
            let body = step.body(drive.root)?;
            let other = match drive.control {
                Control::Ground { surface, .. } => step.body(surface.part).filter(|&floor| step.inverse_mass(floor) > 0.0),
                _ => None,
            };
            Some(Connection { owner: drive.manager, bodies: [body, other.unwrap_or(body)] })
        }));
    }

    fn emit(&mut self, step: &Step<'_>, rows: &mut Vec<Row>) {
        let Self { registry, links } = self;
        links.clear();
        for drive in registry.borrow().drives.iter() {
            let Some(id) = step.body(drive.root).filter(|&id| step.awake(id) && step.inverse_mass(id) > 0.0) else { continue };
            let cadence = step.cadence(id);
            if !cadence.first_slice { continue; }
            let Some(pose) = step.part_pose(drive.root) else { continue };
            let (linear, spin) = step.velocities(id);
            let body = Body { id, rot: pose.rot, position: pose.pos, linear, spin, mass: step.inverse_mass(id).recip(), dt: cadence.dt };
            let first = rows.len();
            drive.emit(step, rows, &body, links);
            for row in &mut rows[first..] { row.mechanism = Some(drive.manager); }
        }
    }

    fn supports(&self) -> &[(BodyId, BodyId)] { &self.links }
}

/// "Any Vector3 assigned is automatically unitized", and for UpDirection "a zero, NaN, or infinite value is ignored".
fn unit_setter(engine: &Engine, manager: ClassId, name: NameId, ignores: bool) {
    engine.behaviors.borrow_mut().add_setter(manager, name, Rc::new(move |lua, engine, id, value| {
        let Some(info) = engine.reflection.class_property(manager, name).cloned() else { return Ok(()) };
        let value = convert::coerce(lua, engine, &info, &value)?;
        let unit = frame::vector_of(&value).and_then(Vec3::try_normalize);
        let value = match unit {
            Some(unit) => frame::vector_value(unit),
            None if ignores => return Ok(()),
            None => value,
        };
        crate::lua::instance::set_property(engine, id, name, value);
        Ok(())
    }));
}

pub(in crate::world) fn install_directions(engine: &Engine) {
    let r = &engine.reflection;
    let Some(manager) = r.class_id("ControllerManager") else { return };
    for (name, ignores) in [("FacingDirection", false), ("UpDirection", true)] {
        if let Some(name) = r.name_id(name) { unit_setter(engine, manager, name, ignores); }
    }
}

pub(super) fn install(engine: &Rc<Engine>, sensor: Rc<part_sensor::Names>) {
    let Some(names) = Names::new(&engine.reflection, sensor) else { return };
    let (manager, base) = (names.manager, names.base);
    let shared: Shared = Rc::new(RefCell::new(Registry { names, managers: Vec::new(), drives: Vec::new(), previous: Vec::new(), kept: Vec::new() }));
    {
        let mut state = engine.state.borrow_mut();
        state.dom.count_of_class(manager);
        if let Some(scene) = &mut state.physics { scene.controllers = Some(shared.clone()); }
    }
    {
        let r = engine.reflection.clone();
        let mut behaviors = engine.behaviors.borrow_mut();
        let Some(active) = r.name_id("Active") else { return };
        for class in r.classes.iter().enumerate().filter(|(_, class)| class.is_a(base)).map(|(id, _)| id as ClassId) {
            let shared = shared.clone();
            behaviors.add_getter(class, active, crate::services::getter(move |_, engine, id| {
                let (on, air) = {
                    let registry = shared.borrow();
                    if registry.kept.contains(&id) { return Ok(mlua::Value::Boolean(true)); }
                    let names = &registry.names;
                    let driven = {
                        let state = engine.state.borrow();
                        state.dom.parent_of(id).filter(|&parent| state.dom.at(parent).class == manager)
                            .and_then(|parent| activated(&state, names, parent).filter(|&(controller, ..)| controller == id).map(|(_, kind, root)| (parent, kind, root)))
                    };
                    let on = driven.is_some_and(|(parent, kind, root)| {
                        matches!(kind, Kind::Air | Kind::Swim) || registry.drives.iter().any(|drive| {
                            drive.manager == parent && drive.root == root && matches!((kind, drive.control),
                                (Kind::Ground, Control::Ground { .. }) | (Kind::Climb, Control::Climb { .. }))
                        })
                    });
                    (on, driven.is_some_and(|(_, kind, _)| kind == Kind::Air))
                };
                if on && air { shared.borrow_mut().kept.push(id); }
                Ok(mlua::Value::Boolean(on))
            }));
        }
    }
    rows::register(engine, Controllers { registry: shared, links: Vec::new() });
}
