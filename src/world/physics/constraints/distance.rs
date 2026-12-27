//! The constraints that act along the line between their attachments: a rod, a rope with its winch, a spring, and a plane, which
//! acts along Attachment0's X axis. What each holds comes from its reference page:
//! https://create.roblox.com/docs/reference/engine/classes/RodConstraint, RopeConstraint, SpringConstraint, PlaneConstraint.
use std::{cell::RefCell, rc::Rc};
use glam::Vec3;
use crate::{Engine, InstanceId};
use super::super::rows::{Row, Step};
use super::{Coordinate, Inputs, Keys, Limits, Pair, Rows, drive::servo_command};

#[doc(hidden)]
pub use r_engine_solver::world::physics::constraints::distance::in_solver;
use in_solver::Winch;

/// "Keeps two attachments separated by its defined Length."
#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Rod {
    length: f32,
    /// LimitAngle0 and LimitAngle1 in radians while LimitsEnabled: "the maximum angle between the rod and" each attachment
    lean: Option<[f32; 2]>,
}

impl Rod {
    pub fn read(input: &Inputs<'_>) -> Self {
        let keys = input.keys;
        Self { length: input.number(keys.length).max(0.0),
            lean: input.enabled(keys.hinge_stops.enabled).then(|| keys.rod_angles.map(|key| input.number(key).clamp(0.0, 180.0).to_radians())) }
    }

    pub fn emit(&self, pair: &Pair, rows: &mut Rows<'_>) {
        let along = Coordinate::between(pair);
        pair.lock_row(along.row, along.value - self.length, rows);
        let Some(angles) = self.lean else { return };
        if along.value <= 1e-6 { return; }
        for (side, maximum) in angles.into_iter().enumerate() {
            if maximum >= std::f32::consts::PI { continue; }
            limit_lean(pair, side, along.value, maximum, rows);
        }
    }
}

/// Studio 0.751, rod-cones: the stop balances attachment spin against tangential point speed with a
/// unit arm at either end. On a long rod that still allows the attachment to turn further than the rod.
fn limit_lean(pair: &Pair, side: usize, length: f32, maximum: f32, rows: &mut Rows<'_>) {
    let sign = if side == 0 { 1.0 } else { -1.0 };
    let direction = pair.gap() * (sign / length);
    let axis = pair.frames[side].rot.x_axis;
    let cosine = axis.dot(direction);
    if cosine > maximum.cos() { return; }
    let cross = axis.cross(direction);
    let sine = cross.length();
    if sine <= 1e-6 { return; }
    let normal = cross / sine;
    let mut row = pair.point_row(normal.cross(direction) * sign);
    row.jacobian[side].angular -= normal;
    row.max_impulse = 0.0;
    // A reset from beyond the cone leaves one degree of slack. The cap acts on the cosine error
    // before projection onto the unit tangent. At 90 degrees a fine tick moves a fixed-end rod 0.03 stud.
    let stop = (maximum + 1.0_f32.to_radians()).min(std::f32::consts::PI);
    let cap = 1.0 - (15.0 * pair.ticks as f32).to_radians().cos();
    let gain = 1.0 - 0.12_f32.powi(pair.ticks as i32);
    row.position_target = Some(-gain * (stop.cos() - cosine).clamp(0.0, cap) / (sine * pair.dt));
    row.use_joint_pose_mass();
    rows.push(row);
}

/// "Prevents two attachments from separating further than a defined Length. The attachments can move closer together than this
/// length." With WinchEnabled a motor changes the rope's length to WinchTarget, at WinchSpeed with at most WinchForce. In the
/// recording above a running winch changes Length slowly ([`reel`]), and moves its ends only while they are further apart than that:
/// reeling in, the load keeps up with Length; letting out, it sinks at WinchSpeed to WinchTarget, ahead of Length. Nothing else
/// holds the rope while the winch runs: a load too heavy for WinchForce falls (recording rope_winch/2026-12-17-060246-9c1162).
#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Rope {
    length: f32,
    restitution: f32,
    winch: Option<Winch>,
}

impl Rope {
    pub fn read(input: &Inputs<'_>) -> Self {
        let keys = input.keys;
        let number = |key| input.number(key).max(0.0);
        Self { length: number(keys.length), restitution: input.number(keys.hinge_stops.bounce).clamp(0.0, 1.0),
            winch: input.enabled(keys.winch_enabled).then(|| Winch { target: number(keys.winch_target), speed: number(keys.winch_speed),
                force: number(keys.winch_force), response: number(keys.winch_response) }) }
    }

    pub fn emit(&self, pair: &Pair, rows: &mut Rows<'_>) {
        let along = Coordinate::between(pair);
        if let Some(winch) = self.winch {
            let budget = winch.force * pair.dt;
            if budget > 0.0 && along.value > self.length {
                let mut row = along.row;
                row.target = servo_command(pair, pair.velocity(&row), winch.target - along.value, winch.speed, winch.response);
                row.min_impulse = -budget;
                row.max_impulse = 0.0;
                rows.push(row);
            }
        } else if along.value >= self.length { Limits::stop(&along, pair, along.value - self.length, 1.0, self.restitution, rows); }
    }
}

#[doc(hidden)]
pub struct Winches {
    #[doc(hidden)]
    pub rope: crate::ClassId,
    #[doc(hidden)]
    pub keys: Rc<Keys>,
    /// The Lengths of the coming step
    #[doc(hidden)]
    pub written: RefCell<Vec<(InstanceId, f64)>>,
}

#[doc(hidden)]
pub fn install(engine: &Engine, keys: Rc<Keys>) {
    let Some(rope) = engine.reflection.class_id("RopeConstraint") else { return };
    let mut state = engine.state.borrow_mut();
    state.dom.count_of_class(rope);
    if let Some(scene) = &mut state.physics { scene.winches = Some(Winches { rope, keys, written: RefCell::default() }); }
}

/// A force of Stiffness for each stud from FreeLength and of Damping for each stud/second, at most MaxForce; LimitsEnabled stops it
/// at MinLength and MaxLength "without restitution".
#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Spring {
    rest: f32,
    stiffness: f32,
    damping: f32,
    force: f32,
    stops: Option<Limits>,
}

impl Spring {
    pub fn read(input: &Inputs<'_>) -> Self {
        let keys = input.keys;
        let number = |key| input.number(key).max(0.0);
        let stops = input.enabled(keys.hinge_stops.enabled).then(|| {
            let lower = number(keys.min_length);
            Limits { lower, upper: number(keys.max_length).max(lower), restitution: 0.0 }
        });
        Self { rest: input.number(keys.free_length), stiffness: number(keys.stiffness), damping: number(keys.damping),
            force: number(keys.max_force), stops }
    }

    pub fn emit(&self, step: &Step<'_>, pair: &Pair, rows: &mut Rows<'_>) {
        let along = Coordinate::between(pair);
        if let Some(row) = pair.spring(step, along.row, along.value - self.rest, self.stiffness, self.damping, self.force) { rows.push(row); }
        if let Some(stops) = self.stops { stops.emit(&along, pair, rows); }
    }
}

/// Attachment1 on the plane through Attachment0 "whose normal vector is the primary axis of Attachment0. Both parent assemblies
/// remain free to translate and rotate unless otherwise constrained."
#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Plane;

impl Plane {
    pub fn emit(&self, pair: &Pair, rows: &mut Rows<'_>) {
        let normal: Vec3 = pair.frames[0].rot.x_axis;
        let row: Row = pair.rail_row(normal);
        pair.lock_row(row, pair.gap().dot(normal), rows);
    }
}
