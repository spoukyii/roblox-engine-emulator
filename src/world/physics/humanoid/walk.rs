//! Independent Running rigs on stationary horizontal box faces. Stage one frame,
//! checking the full sensor and collision sweeps before changing any body. The
//! ordinary solver owns interacting bodies. After gathering contacts it can
//! still hand independent motor blocks to the same impulse routines.
#[doc(hidden)]
pub mod angular;
#[doc(hidden)]
pub mod flight {
    pub use r_engine_engine::world::physics::humanoid::walk::flight::*;
}
#[doc(hidden)]
pub mod mixed;
#[doc(hidden)]
pub mod tick {
    pub use r_engine_kinds::world::physics::humanoid::walk::tick::*;
    #[doc(hidden)]
    pub mod in_motion;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::humanoid::walk::tick::in_motion::solve;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::body::BodyId;
}
#[doc(hidden)]
pub mod slice {
    pub use r_engine_engine::world::physics::humanoid::walk::slice::*;
    #[doc(hidden)]
    pub mod in_motion;
    pub use r_engine_services::world::physics::humanoid::walk::slice::in_services;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::humanoid::walk::slice::in_motion::stage;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::in_kinds::Frame;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::humanoid::walk::slice::in_kinds::Lane;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::humanoid::walk::in_kinds::Walk;
}

use glam::{Mat3, Quat, Vec3};
use crate::{State, value::Value};
use super::{Controllers, RUNNING, Rig, floor, motion};
use crate::world::physics::{self as physics, Frame, Physics, FlightShape, body::{Bodies, BodyId, FloorGeometry}, broad::Bounds, collide::{Pose, Shape}, solver};

use physics::{FINE_DT as H, body::TRAPEZOID};
use motion::REST_SPEED;

#[doc(hidden)]
pub use r_engine_kinds::world::physics::humanoid::walk::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::physics::humanoid::walk::in_engine;
#[doc(hidden)]
pub use r_engine_services::world::physics::humanoid::walk::in_services;
use in_kinds::{Filter, Reach, Walk};
use in_engine::{Runner, record_control};
#[doc(hidden)]
pub use in_engine::Batch;
use in_services::{eligible_body, sensor_radius};
use crate::world::physics::humanoid::walk::in_services::RunnerInServices as _;

// solver::sweep_scalar_packed skips bilateral rows on the final sweep.
// Their last update is the direct solve, even if they have not converged.
const EQUALITY_SWEEPS: usize = solver::SWEEPS - 1;

// The impulses on the three linear axes are independent on an anchored floor.
// Still accumulate each impulse before subtracting the old one: the solver rounds
// twice, so directly applying the velocity error changes the settling tail.
#[inline]
fn axis(mut speed: f32, target: f32, inverse: f32, cap: f32) -> f32 {
    let mass = inverse.recip();
    let mut old = 0.0;
    let sweeps = if cap.is_infinite() { EQUALITY_SWEEPS } else { solver::SWEEPS };
    for _ in 0..sweeps {
        let next = (old + (target - speed) * mass).clamp(-cap, cap);
        if next == old { break; }
        speed += inverse * (next - old);
        old = next;
    }
    speed
}

// ldl::Factor::numeric regularizes an equality by one float32 epsilon.
// Retain the f64 factorization and f32 application to round like Factor::solve.
#[inline]
fn pivot(value: f32) -> f64 {
    let d = f64::from(value);
    d + d * f64::from(f32::EPSILON)
}

#[inline(always)]
fn suspension(speed: f32, goal: f32, inverse: f32) -> f32 {
    let projected = axis(speed, goal, inverse, f32::INFINITY);
    let delta = (f64::from(goal) - f64::from(projected)) * pivot(inverse).recip();
    projected + inverse * delta as f32
}

// ExternalEquation::apply_response_packed adds the support row's zero
// angular response before the first motor sweep. A positive impulse thus
// clears -0. Later additions cannot turn +0 back into -0. If that first
// impulse cannot settle the sign, leave the interleaved rows to the solver.
#[inline]
#[doc(hidden)]
pub fn supported_spin(spin: Vec3, speed: f32, goal: f32, inverse: f32) -> Option<Vec3> {
    if !spin.to_array().map(f32::to_bits).contains(&(-0.0f32).to_bits()) { return Some(spin); }
    let impulse = (goal - speed) * inverse.recip();
    (impulse.is_finite() && impulse > 0.0).then_some(spin + Vec3::ZERO)
}

// The angular rows form a dense 3×3 block in X, Z, yaw order. The support
// equality is independent. Use the same lower triangle as ldl::coupling:
// the other triangle can differ by one ulp in the rotated inertia tensor.
#[inline]
fn correct(spin: Vec3, a: Mat3, target: Vec3) -> Vec3 {
    if spin == target { return spin; }
    let x = a.x_axis;
    let z = a.z_axis;
    let y = a.y_axis;
    let dx = pivot(x.x);
    let ix = dx.recip();
    let zx = f64::from(x.z) * ix;
    let yx = f64::from(x.y) * ix;
    let dz = pivot(z.z) - zx * (zx * dx);
    let iz = dz.recip();
    let yz = (f64::from(z.y) - yx * (zx * dx)) * iz;
    let dy = pivot(y.y) - yx * (yx * dx) - yz * (yz * dz);
    let iy = dy.recip();
    let rx = f64::from(target.x) - f64::from(spin.x);
    let rz = f64::from(target.z) - f64::from(spin.z) - rx * zx;
    let ry = f64::from(target.y) - f64::from(spin.y) - rx * yx - rz * yz;
    let cy = ry * iy;
    let cz = rz * iz - cy * yz;
    let cx = rx * ix - cz * zx - cy * yx;
    let mut result = spin;
    // Factor::solve applies the rounded corrections in reverse elimination order.
    if cy as f32 != 0.0 { result += y * cy as f32; }
    if cz as f32 != 0.0 { result += z * cz as f32; }
    if cx as f32 != 0.0 { result += x * cx as f32; }
    result
}

// The same projected Gauss-Seidel sweeps as solver::step, in motor row order.
// Each angular impulse changes all three axes. Keep the accumulated impulse
// subtraction for exactly the same rounding as the general rows.
#[inline]
#[doc(hidden)]
pub fn torque(mut spin: Vec3, inverse: Mat3, target: Vec3) -> Vec3 {
    let mut impulse = Vec3::ZERO;
    let mass = Vec3::new(inverse.x_axis.x, inverse.y_axis.y, inverse.z_axis.z).recip();
    for _ in 0..EQUALITY_SWEEPS {
        let old = impulse;
        impulse.x += (target.x - spin.x) * mass.x;
        if impulse.x != old.x { spin += inverse.x_axis * (impulse.x - old.x); }
        impulse.z += (target.z - spin.z) * mass.z;
        if impulse.z != old.z { spin += inverse.z_axis * (impulse.z - old.z); }
        impulse.y += (target.y - spin.y) * mass.y;
        if impulse.y != old.y { spin += inverse.y_axis * (impulse.y - old.y); }
        if old == impulse { break; }
    }
    correct(spin, inverse, target)
}

// A pass holds the DOM and bodies immutably. The shape and material
// lookup can serve consecutive riders until this pass ends at a gather,
// an emission or a pose update.
#[derive(Clone, Copy)]
struct Platform {
    part: crate::InstanceId,
    material_name: crate::NameId,
    material: Option<super::EnumItemId>,
    body: BodyId,
    shape: usize,
    half: Vec3,
    axes: Option<Mat3>,
}

pub(crate) struct Step<'a> {
    adaptive: bool,
    platform: Option<Platform>,
    state: &'a State,
    b: &'a Bodies,
    frame: Frame<'a>,
    decay: [f32; 2],
    turned: bool,
}

fn turned_floors() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_FLOORS, &ON, |v| v != Some("0"))
}

fn supported(r: &Rig) -> bool {
    let d = r.drive;
    let running = d.state == RUNNING && d.rotates && d.can_support && r.in_range && r.feedback.sampled;
    let transition = r.onset || r.launch_pending || r.lowering.is_some() || r.jumped_from_climb
        || r.feedback.seat.is_some() || r.pair_speed.is_some() || r.saw_air;
    running && !transition && r.floor_velocity == Vec3::ZERO
        && d.clearance > d.size.y * 0.5 && d.size.cmpgt(Vec3::ZERO).all()
}

impl Step<'_> {
    fn platform(&mut self, r: &Rig, i: BodyId) -> Option<Platform> {
        let b = self.b;
        let part = r.floor_part?;
        if r.sensed_floor != Some(part) { return None; }
        let material_name = r.sensor.material_name;
        if self.platform.is_none_or(|p| p.part != part || p.material_name != material_name) {
            let (_, body, index) = b.slot(part)?;
            let shapes = b.part_shapes[index].clone();
            if shapes.len() != 1 || !b.meta[body].anchored { return None; }
            if b.velocity.linear[body] != Vec3::ZERO || b.velocity.spin[body] != Vec3::ZERO { return None; }
            let piece = &b.shapes[shapes.start];
            let Shape::Box { half } = &piece.shape else { return None };
            // A floor turned about the vertical is flat as well: the sensor reads it in its own axes, as `Runner::floor_local` does
            // (`R_ENGINE_WALK_FLOORS=0`: only a floor square to the world).
            let axes = (piece.pose.rot != Mat3::IDENTITY).then_some(piece.pose.rot);
            if axes.is_some_and(|rot| rot.y_axis != Vec3::Y || !turned_floors()) || !piece.collidable
                || !matches!(piece.floor_geometry, FloorGeometry::Collider) {
                return None;
            }
            let material = self.state.dom.raw_get(part, material_name).and_then(Value::as_enum);
            self.platform = Some(Platform { part, material_name, material, body, shape: shapes.start, half: *half, axes });
        }
        let p = self.platform?;
        // These checks depend on the rider even if the floor is unchanged.
        (b.meta[p.body].world == b.meta[i].world && p.material == r.floor && r.sensor.allows(&b.shapes[p.shape])).then_some(p)
    }

    #[inline(always)]
    fn ready(&mut self, index: usize, r: &Rig, checked_part: Option<usize>) -> Option<Runner> {
        let i = r.binding.body?;
        let m = &self.b.meta[i];
        let slice = self.frame.schedule.slice;
        if r.touchdown_brake || r.walk_plane.is_some() || m.through != slice { return None; }
        if slice != 0 && (r.material_frame != Some(self.state.sched.frame) || r.first_observation.is_some()
            || r.parts_frame != r.material_frame || !m.near || m.pair_epoch == self.b.pair_epoch || m.contact
            || m.clock().starting(self.frame.schedule.first + slice) != Some(1)) { return None; }
        match checked_part {
            Some(part) => self.runner(index, r, i, part),
            None => self.prepare(index, r),
        }
    }

    fn prepare(&mut self, index_in_rigs: usize, r: &Rig) -> Option<Runner> {
        let (_, i, part) = self.b.slot(r.drive.root)?;
        if !eligible_body(self.b, i, r) { return None; }
        self.runner(index_in_rigs, r, i, part)
    }

    fn runner(&mut self, index_in_rigs: usize, r: &Rig, i: BodyId, part: usize) -> Option<Runner> {
        if !supported(r) || r.rate.gravity.is_some() || r.rate.impulse_frame == Some(self.state.sched.frame) { return None; }
        let d = r.drive;
        if d.walk.face.is_some() { return None; }
        let b = self.b;
        let mass = b.meta[i].mass;
        let desired = motion::walk_velocity(d.walk, d.speed, Vec3::Y, d.slope_cos);
        let fast = desired.length() >= super::translation::FINE_SPEED;
        let width = if let Some(first) = r.rise {
            if self.frame.schedule.first < first || fast || r.rate.until.is_some() || r.rate.lift > 0.2 { return None; }
            2
        } else if self.adaptive && !self.frame.fixed && b.light_rider(i) {
            if fast != r.rate.until.is_some() { return None; }
            if fast { 1 } else { 2 }
        } else { 1 };
        let heading = desired.normalize_or_zero();
        if heading == Vec3::ZERO { return None; }
        let root = b.part_pose[part];
        // A rider already facing its heading, with no spin and no turn under way, can take the steady advance after the
        // frame's first ordinary tick (steady.rs), which keeps that tick's floor sample for the whole frame. Leave it to
        // that path: this one samples every tick.
        let forward = -Pose { pos: b.pos[i], rot: b.rot_mat[i] }.compose(root).rot.z_axis;
        if b.velocity.spin[i] == Vec3::ZERO && r.turning.can_skip_straight() && forward.cross(heading).y.atan2(forward.dot(heading)) == 0.0 {
            return None;
        }
        let hull = Bounds::walker_hull(b, i, self.turned)?;
        let Platform { body: floor, shape: platform, half, axes, .. } = self.platform(r, i)?;
        let piece = &b.shapes[platform];
        let origin = piece.pose.pos;
        let reach = d.material_reach(true).max(d.clearance);
        let radius = sensor_radius(&d);
        let acceleration = motion::traction(floor::walking_friction(piece.material), mass);
        if !acceleration.is_finite() || acceleration < 0.0 { return None; }
        let w = Walk { body: i, floor, pose: Pose { pos: b.pos[i], rot: b.rot_mat[i] }, rot: b.rot[i],
            linear: b.velocity.linear[i], spin: b.velocity.spin[i], turning: r.turning, feedback: r.feedback,
            relative: r.relative, support: r.support_speed?, offset: r.floor_offset, width, yaw: None };
        let region = Bounds { lo: Vec3::splat(f32::INFINITY), hi: Vec3::splat(f32::NEG_INFINITY) };
        Some(Runner { index: index_in_rigs, motion: w, drive: d, root, hull, origin, half, axes, platform,
            reach, radius, heading, desired, acceleration, rising: r.rise.is_some(), region, swept: region, roots: region, filter: Filter::of(b, i, Some(r.sensor)) })
    }

    // Both scalar and packed rotations take their targets here. Support, traction,
    // floor coverage and collision checks are identical for every group size.
    #[inline]
    fn targets<const SINGLE: bool, const SAVE: bool>(&self, runner: &mut Runner, slice: usize) -> Option<Vec3> {
        let Runner { drive: d, root, origin, half, reach, radius, heading, desired, acceleration, .. } = *runner;
        let w = &runner.motion;
        let (i, floor) = (w.body, w.floor);
        let b = self.b;
        let m = &b.meta[i];
        let inv = b.inv_mass[i];
        let mass = m.mass;
        let top = origin.y + half.y;
        let half_size = d.size * 0.5;
        let count = self.frame.schedule.count;
        let frame = self.state.sched.frame;
        let pose = if root.rot == Mat3::IDENTITY { Pose { pos: w.pose.pos + w.pose.rot * root.pos, rot: w.pose.rot } } else { w.pose.compose(root) };
        let p = pose.pos;
        let (point, lift) = runner.support(pose)?;
        let w = &mut runner.motion;
        let v = w.linear;
        let dt = if slice == 0 { self.frame.dt } else { (count - slice) as f32 * H };
        let (moved, spin) = if slice == 0 { (m.predicted.moved, m.predicted.omega) }
            else { ((v + self.frame.gravity * dt) * dt, w.spin) };
        let sweep = runner.hull.walker(m.radius, w.pose, moved, spin, dt)?;
        if sweep.lo.y <= top { return None; }
        runner.swept = runner.swept.join(sweep);
        runner.roots = runner.roots.join(Bounds { lo: p, hi: p });
        runner.region = runner.region.join(Bounds { lo: p - Vec3::new(radius, reach, radius), hi: p + Vec3::new(radius, half_size.y, radius) }).join(sweep);
        if SINGLE || SAVE || slice + 1 == count {
            w.feedback.sampled = true;
            w.feedback.ground = true;
            w.feedback.airborne = 0.0;
            w.feedback.ladder = false;
            w.feedback.speed = v.length();
            w.feedback.spin = w.spin.length();
            w.relative = v;
            w.offset = point - b.pos[floor];
        }
        if lift > 0.06 { return None; }
        let walking = runner.rising || self.adaptive && !self.frame.fixed && b.light_rider(i);
        let pair = walking && desired.length() < super::translation::FINE_SPEED
            && w.turning.walk_in_pairs(frame, -pose.rot.z_axis, d.walk.direction);
        w.width = if pair { super::translation::paired_width(self.frame.schedule.first + slice) } else { 1 };
        w.support = if walking { motion::spring_step(lift, v.y, d, mass, H, w.width, false, d.gravity) }
            else { motion::support_speed(lift, v.y, H) };
        let planar = v.with_y(0.0);
        let target = motion::planar_step(planar, desired, acceleration, mass, H, w.width);
        w.linear += self.frame.gravity * H;
        let vertical = w.linear.y;
        if walking { w.linear = target.with_y(w.support); }
        else { w.linear.y = suspension(vertical, w.support, inv); }
        if !walking && target != planar {
            let cap = mass * acceleration * H * w.width as f32;
            w.linear.x = axis(v.x, target.x, inv, cap);
            w.linear.z = axis(v.z, target.z, inv, cap);
        }
        let forward = -pose.rot.z_axis;
        let angle = if slice == 0 { forward.cross(heading).y.atan2(forward.dot(heading)) } else { 0.0 };
        let yaw = if walking && self.adaptive && motion::upright_axis(pose.rot.y_axis, w.spin, b.inv_inertia[i].y_axis) {
            let angle = motion::heading_error(forward, d.walk.direction);
            let inertia = (b.local_inertia(i).y_axis.y, b.inv_inertia[i].y_axis.y);
            let speed = w.turning.motor(frame, angle, w.spin.y, (w.width, H), inertia);
            w.yaw = Some(speed);
            speed
        } else {
            w.yaw = None;
            w.turning.speed(frame, angle, w.spin.y, H, w.width != 1 || v.y.abs() <= REST_SPEED, self.decay)
        };
        let restore = motion::upright_speed(pose.rot.y_axis.cross(Vec3::Y), w.spin, true, H, self.decay[0]);
        w.spin = supported_spin(w.spin * self.decay[0], vertical, w.support, inv)?;
        // A single tick leaves pose integration to the ordinary step. The
        // sensor and the motor both need the pose at the start of that tick.
        if !SINGLE {
            // Match integrate_pose_from's addition of the zero correction for signed zeros.
            let correction = if w.width == 1 { Vec3::ZERO } else { w.linear * (w.width as f32 - 1.0) };
            w.pose.pos += (w.linear + correction) * H;
            if w.width != 0 && w.yaw.is_some() {
                w.pose.pos = b.rider_centre(i, w.pose.pos, w.pose.rot);
            }
        }
        Some(restore.with_y(yaw))
    }

    // A mixed frame needs every intermediate pose for broadphase escape
    // tests. The fully isolated frame only needs the final result.
    #[inline(always)]
    fn predict<const SAVE: bool>(&mut self, results: &mut Vec<Runner>, rigs: &[Rig], packed: bool, poses: &mut [Walk]) -> bool {
        let mut failed = Vec::new();
        let mut remaining = results.as_mut_slice();
        if packed {
            let (groups, tail) = remaining.as_chunks_mut::<4>();
            for group in groups {
                if self.packed::<SAVE>(group, poses, rigs.len()).is_some() { continue; }
                // A stationary lane skips normalization. Restart this group
                // from the original, still untouched, bodies.
                for runner in group {
                    let Some(fresh) = self.prepare(runner.index, &rigs[runner.index]) else { return false };
                    *runner = fresh;
                    if self.scalar::<SAVE>(runner, poses, rigs.len()).is_none() {
                        if !SAVE { return false; }
                        failed.push(runner.index);
                    }
                }
            }
            remaining = tail;
        }
        for runner in remaining {
            if self.scalar::<SAVE>(runner, poses, rigs.len()).is_none() {
                if !SAVE { return false; }
                failed.push(runner.index);
            }
        }
        // Mixed prediction may lose one rider without losing its neighbours.
        // Failures are in visit order. Leave the common successful groups in place.
        if !failed.is_empty() {
            let mut failed = failed.into_iter().peekable();
            results.retain(|r| failed.next_if_eq(&r.index).is_none());
        }
        true
    }

    fn scalar<const SAVE: bool>(&self, runner: &mut Runner, poses: &mut [Walk], stride: usize) -> Option<()> {
        let b = self.b;
        let i = runner.motion.body;
        let mut inverse = b.inv_inertia[i];
        for slice in self.frame.schedule.slice..self.frame.schedule.count {
            let goal = self.targets::<false, SAVE>(runner, slice)?;
            let w = &mut runner.motion;
            if let Some(yaw) = w.yaw {
                w.spin = Vec3::Y * yaw;
                if w.width != 0 && yaw != 0.0 {
                    w.pose.rot = crate::world::gravity::in_solver::turn_basis(w.pose.rot, w.spin, H * w.width as f32);
                    w.rot = Quat::from_mat3(&w.pose.rot).normalize();
                    inverse = w.pose.rot * b.local_inverse(i) * w.pose.rot.transpose();
                }
                if SAVE { poses[slice * stride + runner.index] = *w; }
                continue;
            }
            w.spin = torque(w.spin, inverse, goal);
            let turn = Quat::from_scaled_axis((w.spin + Vec3::ZERO) * H);
            if turn != Quat::IDENTITY {
                let axes = w.pose.rot;
                let momentum = axes * (b.local_inertia(i) * (axes.transpose() * w.spin));
                let deflection = inverse * w.spin.cross(momentum) * (0.5 * H * H);
                if deflection.length_squared() > TRAPEZOID { return None; }
                w.rot = (turn * w.rot).normalize();
                w.pose.rot = Mat3::from_quat(w.rot);
                inverse = w.pose.rot * b.local_inverse(i) * w.pose.rot.transpose();
                w.spin = inverse * momentum;
            }
            if SAVE { poses[slice * stride + runner.index] = *w; }
        }
        Some(())
    }

    fn packed<const SAVE: bool>(&self, group: &mut [Runner; 4], poses: &mut [Walk], stride: usize) -> Option<()> {
        let mut angular = angular::Group::new(self.b, group.each_ref().map(|r| r.motion.body));
        for slice in self.frame.schedule.slice..self.frame.schedule.count {
            let mut goals = [Vec3::ZERO; 4];
            for (runner, target) in group.iter_mut().zip(&mut goals) { *target = self.targets::<false, SAVE>(runner, slice)?; }
            if group.iter().any(|runner| runner.motion.yaw.is_some()) { return None; }
            let start = group.each_ref().map(|r| r.motion.spin);
            let solved = angular.advance(start, goals)?;
            for (runner, result) in group.iter_mut().zip(solved) {
                let w = &mut runner.motion;
                (w.rot, w.pose.rot, w.spin) = result;
                if SAVE { poses[slice * stride + runner.index] = *w; }
            }
        }
        Some(())
    }
}

// A vertical controller takes its ordinary step in a separate column. With
// zero horizontal input, velocity, tilt and spin, every motor and gravity
// impulse is vertical. Exclude anything that could supply a contact impulse.
impl Step<'_> {
    fn vertical_region(&self, r: &Rig, floor: &Runner) -> Option<Bounds> {
        let d = r.drive;
        if !matches!(d.state, RUNNING | super::JUMPING | super::FREEFALL | super::LANDED)
            || r.jumped_from_climb || r.lowering.is_some() || r.onset || r.rise.is_some() || r.pair_speed.is_some()
            || r.floor_velocity != Vec3::ZERO || !r.feedback.sampled { return None; }
        let b = self.b;
        let (_, i, part) = b.slot(d.root)?;
        let m = &b.meta[i];
        let v = b.velocity.linear[i];
        let pose = Pose { pos: b.pos[i], rot: b.rot_mat[i] };
        let root = pose.compose(b.part_pose[part]);
        if !eligible_body(b, i, r) || root.rot.y_axis != Vec3::Y || b.velocity.spin[i] != Vec3::ZERO
            || v.with_y(0.0) != Vec3::ZERO || !v.is_finite() || self.frame.gravity.y > 0.0 { return None; }
        // A falling rig clear of the support spring follows gravity. A
        // launch or compressed spring opposes the fall. Include another
        // gravity interval for the next gather's predicted sweep.
        let dt = self.frame.schedule.count as f32 * H;
        let fall = (v.y.min(0.0) + self.frame.gravity.y * (2.0 * dt)) * dt;
        let drop = fall.min(m.predicted.moved.y) - solver::MARGIN;
        let hull = Bounds::walker_hull(b, i, self.turned)?;
        let mut region = hull.walker(m.radius, pose, Vec3::Y * drop, Vec3::ZERO, dt)?;
        if floor.axes.is_some() || region.lo.y <= floor.origin.y + floor.half.y { return None; }
        let radius = sensor_radius(&d);
        region = region.join(Bounds { lo: root.pos - Vec3::splat(radius), hi: root.pos + Vec3::splat(radius) });
        let edge = (region.hi - floor.origin).max(floor.origin - region.lo);
        if edge.x >= floor.half.x || edge.z >= floor.half.z { return None; }
        // Nothing else may be above the rig or below it, apart from the floor.
        region.lo.y = f32::MIN;
        region.hi.y = f32::MAX;
        Some(region)
    }
}

pub(in crate::world::physics) fn begin(state: &State, count: usize) {
    if let Some(handle) = &state.humanoids.control {
        let mut controls = handle.borrow_mut();
        let n = controls.rigs.len();
        let ticks = n * count;
        let batch = &mut controls.walkers;
        batch.pending = false;
        batch.mixed.held = 0;
        batch.rig_ticks += ticks;
        if let Some(stats) = &mut batch.stats {
            stats.frames += n;
            stats.seen.clear();
            stats.seen.resize(n, false);
        }
    }
}

fn check_motion(b: &Bodies, r: &Rig, w: &Walk, number: u64) {
    let i = w.body;
    assert_eq!(b.pos[i].to_array().map(f32::to_bits), w.pose.pos.to_array().map(f32::to_bits), "walk position {i} frame {number}");
    assert_eq!(b.rot[i].to_array().map(f32::to_bits), w.rot.to_array().map(f32::to_bits), "walk rotation {i} frame {number}");
    assert_eq!(b.velocity.linear[i].to_array().map(f32::to_bits), w.linear.to_array().map(f32::to_bits), "walk velocity {i} frame {number}");
    assert_eq!(b.velocity.spin[i].to_array().map(f32::to_bits), w.spin.to_array().map(f32::to_bits), "walk omega {i} frame {number}");
    assert_eq!(r.support_speed.map(f32::to_bits), Some(w.support.to_bits()), "walk support {i} frame {number}");
    assert_eq!(r.relative.to_array().map(f32::to_bits), w.relative.to_array().map(f32::to_bits), "walk relative {i} frame {number}");
    assert_eq!(r.floor_offset.to_array().map(f32::to_bits), w.offset.to_array().map(f32::to_bits), "walk floor {i} frame {number}");
    assert_eq!(r.feedback.ground, w.feedback.ground);
    assert_eq!(r.feedback.speed.to_bits(), w.feedback.speed.to_bits());
    assert_eq!(r.feedback.spin.to_bits(), w.feedback.spin.to_bits());
}

pub(in crate::world::physics) fn finish(state: &State, b: &mut Bodies, frame: Frame<'_>) {
    let Some(handle) = &state.humanoids.control else { return };
    let mut controls = handle.borrow_mut();
    let Controllers { walkers: batch, rigs, .. } = &mut *controls;
    if std::mem::take(&mut batch.mixed.held) > 0 {
        // Each mixed tick has already installed or verified its own state.
        batch.pending = false;
    }
    if std::mem::take(&mut batch.pending) {
        if batch.check {
            for runner in &batch.results {
                check_motion(b, &rigs[runner.index], &runner.motion, state.sched.frame);
            }
        } else {
            commit(b, batch, rigs, frame, state.sched.frame);
        }
    }
    if let Some(stats) = &batch.stats {
        eprintln!("WALK {} {} {} {} {} {} {} {} {}", state.sched.frame, batch.rig_ticks, batch.full_ticks, batch.direct_ticks,
            stats.frames, stats.whole, stats.tails, stats.direct, stats.observations);
    }
}

// A separate drive may have already taken its entire coarse step. Check its
// *solved* position and velocity, including any promotion that could cut the
// step short. Keep the ordinary first slice and all its mover feedback.
fn finished_drive(b: &Bodies, i: BodyId, frame: Frame<'_>, turned: bool) -> Option<Bounds> {
    let m = &b.meta[i];
    if m.held || !m.valid || m.contact || m.invalid_rotation || !m.constrained || m.through < frame.schedule.count
        || m.first || m.parts.len() != 1 || m.board.is_some() { return None; }
    let velocity = b.velocity.linear[i];
    let FlightShape::Cube { speed_cut, .. } = m.flight_shape else { return None };
    if m.driven_rate.ceiling != Some(m.stride) || physics::cube_stride(velocity, speed_cut) != m.stride { return None; }
    let remaining = frame.schedule.slice..frame.schedule.count;
    if remaining.clone().any(|slice| m.clock().starting(frame.schedule.first + slice).is_some()) { return None; }
    let dt = remaining.len() as f32 * H;
    let pose = Pose { pos: b.pos[i], rot: b.rot_mat[i] };
    Bounds::walker_hull(b, i, turned)?.walker(m.radius, pose, (velocity + frame.gravity * dt) * dt, b.velocity.spin[i], dt)
}

pub(in crate::world::physics) fn advance(scene: &mut Physics, state: &State, frame: Frame<'_>) -> bool {
    let Some(handle) = &state.humanoids.control else { return false };
    let mixed = frame.schedule.slice != 0;
    if frame.air.is_some() || !scene.bodies.drive_samples.is_empty()
        || !scene.broad.pairs.is_empty() || !scene.broad.held.is_empty() || !scene.broad.touch_pairs.is_empty() { return false; }
    if mixed {
        if frame.schedule.count <= frame.schedule.slice || scene.sources.active_count() != 2
            || !scene.sources.invalid_rotations.get_mut().is_empty() { return false; }
    } else if !scene.sources.only_source() { return false; }
    let mut controls = handle.borrow_mut();
    let Controllers { rigs, steady, activity, translation, walkers: batch, .. } = &mut *controls;
    let b = &mut scene.bodies;
    // A listener's touches stay with the ordinary step: so does a crowd with a rider whose parts or floor could touch.
    let listening = scene.events.listening();
    if listening && !batch.mixed.each { return false; }
    if batch.pending || rigs.is_empty() || !batch.enabled || steady.ordinary_rows() || translation.enabled || (activity.awake.len() != b.awake.len()) != mixed { return false; }
    if mixed {
        batch.stepping.clear();
        batch.stepping.resize(b.meta.len(), false);
    }
    batch.results.clear();
    batch.regions.clear();
    let decay = motion::turn_decay(H);
    let mut step = Step { state, b, frame, decay, platform: None, turned: batch.turned, adaptive: !mixed && translation.adaptive() };
    let mut split = false;
    let sleeping = activity.awake.len() != rigs.len();
    let asleep = |r: &Rig| sleeping && r.binding.body.is_some_and(|id| b.live(id) && scene.sleep.sleeping(id));
    let mut awake = 0;
    for (index, r) in rigs.iter().enumerate() {
        if asleep(r) { continue; }
        awake += 1;
        if !mixed && r.drive.walk.scaled() == Vec3::ZERO {
            split = true;
            continue;
        }
        let Some(result) = step.prepare(index, r) else { return false };
        if mixed { batch.stepping[result.motion.body] = true; }
        batch.results.push(result);
    }
    if awake != activity.awake.len() { return false; }
    let Some(first) = batch.results.first() else { return false };
    if split {
        let platform = first.platform;
        for r in rigs.iter().filter(|r| !asleep(r) && r.drive.walk.scaled() == Vec3::ZERO) {
            let Some(region) = step.vertical_region(r, first) else { return false };
            if !scene.broad.isolated(region, platform) { return false; }
            batch.regions.push((region, Reach { region, body: region, filter: None }));
        }
    }
    if !step.predict::<false>(&mut batch.results, rigs, batch.packed, &mut []) { return false; }
    for runner in &batch.results {
        if !runner.clear(b, &scene.broad) || listening && runner.touches(b) || scene.placed.iter().any(|&p| runner.region.meets(p)) { return false; }
        batch.regions.push((runner.region, runner.reach()));
    }
    if mixed {
        // Only independent LinearVelocity drives may accompany the rigs.
        let mut drives = 0;
        for link in &scene.sources.connections {
            let Some(owner) = state.dom.get(link.owner) else { return false };
            if Some(owner.class) == scene.names.humanoid { continue; }
            let [a, other] = link.bodies;
            if Some(owner.class) != scene.names.linear_velocity || a != other || batch.stepping[a] { return false; }
            drives += 1;
        }
        if drives == 0 { return false; }
        for &i in &b.awake {
            if batch.stepping[i] { continue; }
            let Some(region) = finished_drive(b, i, frame, batch.turned) else { return false };
            batch.regions.push((region, Reach { region, body: region, filter: None }));
        }
    }
    if !Bounds::disjoint(&mut batch.regions, |x, y| Reach::apart(b, x, y)) { return false; }
    batch.full_ticks += batch.results.len() * (frame.schedule.count - frame.schedule.slice);
    if let Some(stats) = &mut batch.stats {
        if mixed { stats.tails += batch.results.len(); } else { stats.whole += batch.results.len(); }
    }
    if split || batch.check {
        // Hold only while the independent columns take the ordinary path.
        // Leave the actual bodies untouched in check mode.
        batch.pending = true;
        if !batch.check {
            for runner in &batch.results { b.meta[runner.motion.body].held = true; }
        }
        return false;
    }
    if !mixed {
        scene.islands.begin(b.meta.len(), &b.awake);
        scene.driven_bodies.clear();
        scene.sources.world_clock.reset(frame.fixed);
        b.pair_epoch += 1;
        scene.sources.connections.clear();
    }
    commit(b, batch, rigs, frame, state.sched.frame);
    true
}

/// Whether every body a script placed since the last frame is a rig's own (`R_ENGINE_WALK_POSES=0`: never).
/// Whether the walkers' frame paths take frames that follow a body falling asleep or waking (`R_ENGINE_WALK_SLEEP=0`: from the
/// second tick on, as before).
pub(in crate::world::physics) fn sleep_scene() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_SLEEP, &ON, |v| v != Some("0"))
}

/// Whether the walkers' frame paths take frames after a script placed parts that are no rig's (`R_ENGINE_WALK_PLACED=0`: the
/// ordinary solver takes every walker then).
pub(in crate::world::physics) fn placed_scene() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_PLACED, &ON, |v| v != Some("0"))
}

pub(in crate::world::physics) fn rider_body(state: &State, id: BodyId) -> bool {
    state.humanoids.control.as_ref().is_some_and(|handle| handle.borrow().activity.only_rider(id).is_some())
}

pub(in crate::world::physics) fn posed_rigs(state: &State, placed: &[BodyId]) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_POSES, &ON, |v| v != Some("0")) { return false; }
    let Some(handle) = &state.humanoids.control else { return false };
    let controls = handle.borrow();
    !placed.is_empty() && placed.iter().all(|&id| controls.activity.only_rider(id).is_some())
}

fn commit(b: &mut Bodies, batch: &mut Batch, rigs: &mut [Rig], frame: Frame<'_>, number: u64) {
    for runner in &batch.results {
        // This path bypasses Sources::record_support. Mixed ticks still
        // record their floor through the normal end-of-frame pass.
        b.meta[runner.motion.body].support = Some(runner.motion.floor);
        commit_one(b, &mut rigs[runner.index], &runner.motion, frame.schedule.count, number);
    }
    if crate::testing::on() { batch.frames += 1; }
}

#[inline(always)]
fn commit_one(b: &mut Bodies, r: &mut Rig, w: &Walk, through: usize, number: u64) {
    let i = w.body;
    record_control(r, w, number);
    let m = &mut b.meta[i];
    m.held = false;
    m.near = true;
    m.constrained = true;
    m.stride = 1;
    m.through = through;
    m.last_pose_dt = H;
    m.driven_rate.ceiling = Some(0);
    b.meta[w.floor].constrained = true;
    b.correction.linear[i] = Vec3::ZERO;
    b.correction.spin[i] = Vec3::ZERO;
    b.pos[i] = w.pose.pos;
    b.orientation_axes(i, w.rot, w.pose.rot);
    b.velocity.linear[i] = w.linear;
    b.velocity.spin[i] = w.spin;
    b.place_shapes(i);
}
