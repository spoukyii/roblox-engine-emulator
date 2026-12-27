//! The legacy Humanoid supplies inputs and owns events before Stepped. This source
//! reads those inputs after PreSimulation and applies impulses to the same bodies as contacts.
#[doc(hidden)]
pub mod activity {
    pub use r_engine_engine::world::physics::humanoid::activity::*;
}
pub(crate) mod auto_jump;
#[doc(hidden)]
pub mod floor {
    pub use r_engine_services::world::physics::humanoid::floor::*;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::humanoid::floor::in_kinds::{Sensor, Surface, WalkPlane};
}
#[doc(hidden)]
pub mod climb {
    pub use r_engine_services::world::physics::humanoid::climb::*;
}
#[doc(hidden)]
pub mod motion {
    pub use r_engine_kinds::world::physics::humanoid::motion::*;
    #[doc(hidden)]
    pub mod in_motion;
    pub use r_engine_services::world::physics::humanoid::motion::in_services;
    pub use crate::world::physics::humanoid::motion::in_motion::{clearance, touchdown_speed, drive_speed, AIR_ACCELERATION, walk_velocity, launch_speed};
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::humanoid::motion::in_motion::{traction, turn_decay, lowering_speed, pulls_down, upright_speed, planar_step, spring_step};
    #[allow(unused_imports)]
    pub(crate) use r_engine_services::world::physics::humanoid::motion::in_services::{SUPPORT_SLOP, REST_SPEED};
}
pub(in crate::world) mod ragdoll;
#[doc(hidden)]
pub mod scale;
#[doc(hidden)]
pub mod seat;
#[doc(hidden)]
pub mod steady {
    pub use r_engine_kinds::world::physics::humanoid::steady::*;
    #[doc(hidden)]
    pub mod in_motion;
    pub use r_engine_services::world::physics::humanoid::steady::in_services;
    #[allow(unused_imports)]
    pub(crate) use r_engine_services::world::physics::humanoid::steady::in_services::end_position;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::humanoid::steady::in_motion::after_substep;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::body::Bodies;
}
pub(in crate::world) mod swim;
#[doc(hidden)]
pub mod walk;
#[doc(hidden)]
pub mod translation {
    pub use r_engine_engine::world::physics::humanoid::translation::*;
    #[doc(hidden)]
    pub mod in_motion;
    pub use r_engine_services::world::physics::humanoid::translation::in_services;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::humanoid::translation::in_motion::{enabled, completed};
    pub use r_engine_services::world::physics::humanoid::translation::in_services::GroupsInServices;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::body::BodyId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_engine::in_engine::State;
}

use std::{cell::RefCell, rc::Rc};
use glam::Vec3;
use crate::{Engine, InstanceId, NameId, Reflection, State, instance, reflection::EnumItemId, value::Value};
use crate::world::{frame, humanoid as state_machine};
use super::rows::{self, BodyId, Jacobian, Row, Step};
use super::collide::Pose;
use floor::{Footprint, Sensor, Surface};
use state_machine::{CLIMBING, DEAD, FLYING, FREEFALL, GETTING_UP, JUMPING, LANDED, RAGDOLL, RUNNING, SWIMMING};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::humanoid::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::physics::humanoid::in_engine;
#[doc(hidden)]
pub use r_engine_services::world::physics::humanoid::in_services;
pub(crate) mod in_motion;
use in_kinds::{Names, material_reach};
#[doc(hidden)]
pub use in_kinds::{Drive, Feedback, WalkInput};
pub(crate) use in_engine::Handle;
#[doc(hidden)]
pub use in_engine::{Controllers, Rig};
pub(crate) use in_services::Input;
use crate::world::physics::humanoid::in_services::DriveInServices as _;
use crate::world::physics::humanoid::in_services::RigInServices as _;
use crate::world::physics::humanoid::translation::in_services::GroupsInServices as _;
use crate::world::physics::terrain::in_motion::GroundInMotion as _;

struct Motors {
    controls: Handle,
    supports: Vec<(BodyId, BodyId)>,
    redundant: Vec<(usize, BodyId)>,
    // Count only bodies used by this emission. Slots outside the current generation
    // belong to an earlier step, including sleeping mechanisms and destroyed parts.
    uses: Vec<(u64, u8)>,
    generation: u64,
}

pub(super) fn drives_root(state: &State, root: InstanceId) -> bool {
    let Some(handle) = &state.humanoids.control else { return false };
    let Some(holder) = state.dom.at(root).parent else { return false };
    let controls = handle.borrow();
    controls.holders.get(holder.index as usize).is_some_and(|&n| n != 0)
        && state.dom.at(holder).children.iter().any(|&id| controls.index(id).is_some_and(|i| controls.rigs[i].drive.root == root))
}

fn count_drive(uses: &mut Vec<(u64, u8)>, generation: u64, body: BodyId) {
    if uses.len() <= body { uses.resize(body + 1, (0, 0)); }
    let (stamp, count) = &mut uses[body];
    if *stamp == generation { *count = 2; } else { (*stamp, *count) = (generation, 1); }
}

impl rows::Source for Motors {
    fn active(&self) -> bool {
        self.controls.borrow().activity.active()
    }

    fn bodies_changed(&mut self, step: &Step<'_>, changes: &[rows::BodyChange]) {
        self.controls.borrow_mut().bodies_changed(step, changes);
    }

    fn connections(&mut self, step: &Step<'_>, out: &mut Vec<rows::Connection>) {
        let mut controls = self.controls.borrow_mut();
        controls.bind(step);
        let Controllers { activity, slots, rigs, walkers, .. } = &mut *controls;
        for id in &activity.awake {
            let r = &mut rigs[slots[id.index as usize]];
            r.first_observation = None;
            let saved = r.binding.body.and_then(|body| walkers.mixed.floor(body).map(|floor| [body, floor]));
            if let Some(bodies) = saved && !walkers.check {
                // Preserve both the registration order and the ordinary floor connection's clock.
                r.parts_frame = Some(step.state.sched.frame);
                out.push(rows::Connection { owner: *id, bodies });
                continue;
            }
            let Some(body) = r.binding.body.filter(|&b| step.awake(b)) else { continue };
            if !r.drive.driven() { continue; }
            let Some(pose) = step.part_pose(r.drive.root) else { continue };
            r.parts_frame = Some(step.state.sched.frame);
            let (observation, ladder) = r.observe(step, body, pose);
            r.first_observation = Some((observation, ladder));
            let floor = observation.floor.filter(|s| {
                if r.launch_pending || r.drive.state == JUMPING || !r.drive.can_support { return false; }
                let (linear, spin) = step.velocities(s.body);
                let floor_v = linear + spin.cross(s.point - step.centre(s.body));
                let v = step.drive_velocities(body).0.y - floor_v.y;
                let fall = (r.drive.gravity * step.frame_dt - v).max(0.0) * step.frame_dt;
                let gap = pose.pos.y - s.height;
                gap <= r.drive.clearance + fall + motion::SUPPORT_SLOP || r.lowering == Some(s.part)
                    || r.drive.state == RUNNING && gap <= r.drive.material_reach(r.in_range)
            });
            let partner = ladder.filter(|_| r.drive.state == CLIMBING).map(|l| l.body)
                .or_else(|| floor.map(|s| s.body)).unwrap_or(body);
            if walkers.check { walkers.mixed.expect(*id, saved.unwrap_or([body, partner])); }
            out.push(rows::Connection { owner: *id, bodies: [body, partner] });
        }
    }

    fn emit(&mut self, step: &Step<'_>, rows: &mut Vec<Row>) {
        self.supports.clear();
        self.redundant.clear();
        self.generation += 1;
        let start = rows.len();
        let mut controls = self.controls.borrow_mut();
        controls.bind(step);
        let Controllers { names, rigs, slots, activity, changed, steady, translation, walkers, pushes, advances, .. } = &mut *controls;
        advances.clear();
        let trial = translation.enabled && translation.prepare(step, activity, slots, rigs);
        let first = steady.first_emission(step.state.sched.frame);
        let decay = motion::turn_decay(step.dt);
        for id in &activity.awake {
            let index = slots[id.index as usize];
            let r = &mut rigs[index];
            let Some(body) = r.binding.body else { continue };
            if !step.awake(body) || !walkers.check && walkers.mixed.floor(body).is_some() {
                // A direct motor still counts as a drive and a support in emission
                // order. Redundancy indices exist only for rows in the solver buffer.
                if let Some(floor) = walkers.mixed.floor(body).or_else(|| walkers.slices.floor(index)) {
                    count_drive(&mut self.uses, self.generation, body);
                    self.supports.push((body, floor));
                }
                continue;
            }
            if r.drive.driven() && !step.cadence(body).first_slice { continue; }
            let first_row = rows.len();
            count_drive(&mut self.uses, self.generation, body);
            let Some(pose) = step.part_pose(r.drive.root) else { continue };
            let drive = r.drive;
            let (v, spin) = step.velocities(body);
            let incoming = step.incoming_impulse(body);
            if incoming.is_some() { r.rate.impulse_frame = Some(step.state.sched.frame); }
            let (drive_v, drive_spin) = if incoming.is_some() { step.drive_velocities(body) } else { (v, spin) };
            let reach = drive.material_reach(true).max(drive.clearance);
            r.parts_frame = Some(step.state.sched.frame);
            let verify = walkers.check && r.first_observation.is_some() && r.material_frame == Some(step.state.sched.frame);
            let (observation, ladder) = r.first_observation.take().unwrap_or_else(|| r.observe(step, body, pose));
            // slopes-steps: at each pavement/ramp crossing the same blend
            // drove every tick in the frame, including after a ray crossed the seam.
            let new_sample = r.material_frame != Some(step.state.sched.frame);
            if new_sample { r.walk_plane = observation.walk_plane; }
            if verify {
                let (expected, climb) = r.observe(step, body, pose);
                let bits = |s: floor::Surface| (s.body, s.part, s.point.to_array().map(f32::to_bits), s.height.to_bits(),
                    s.normal.to_array().map(f32::to_bits), s.friction.to_bits(), s.material);
                assert_eq!(observation.floor.map(bits), expected.floor.map(bits));
                assert_eq!(observation.clear, expected.clear);
                assert_eq!(observation.flat_margin.to_bits(), expected.flat_margin.to_bits());
                assert_eq!(ladder.is_some(), climb.is_some());
                assert_eq!(observation.wall_floor.map(f32::to_bits), expected.wall_floor.map(f32::to_bits));
                assert_eq!(observation.possible_ladder, expected.possible_ladder);
                assert_eq!(observation.walk_plane.is_some(), expected.walk_plane.is_some());
            }
            let (support_y, walk_pairs) = if translation.enabled && let Some(track) = translation.rider(index) {
                track.sample(step, body, r, trial.then_some(observation), pose, v)
            } else { (pose.pos.y, None) };
            if translation.rider(index).is_some_and(|track| track.pairing()) { translation.paired(step.fine_tick()); }
            let isolated_floor = walk_pairs.is_some();
            let floor = observation.floor.filter(|_| drive.state != DEAD);
            r.feedback.ladder = ladder.is_some();
            let walk_plane = r.walk_plane.filter(|_| drive.state == RUNNING && floor.is_some_and(|s| step.inverse_mass(s.body) == 0.0));
            let ledge = walk_plane.is_some_and(floor::WalkPlane::ledge);
            let lift = floor.map_or(0.0, |s| {
                let height = walk_plane.and_then(|plane| plane.support_height(pose.pos)).unwrap_or(s.height);
                height + drive.clearance - support_y
            });
            let lift = r.sampled_lift(incoming, floor, lift);
            // At birth a light, upright rider on a fixed floor starts on the
            // fine grid. A rig arriving after the state step already spent
            // that prefix in free fall before it acquired a controller.
            if !r.feedback.sampled && drive.state == RUNNING && step.pairs_rider(body)
                && lift != 0.0 && pose.rot.y_axis == Vec3::Y {
                let start = if step.starting_fine(body) { (step.fine_tick() + 1).next_multiple_of(2) } else { 0 };
                r.rise = Some(start);
            }
            let previous_floor = r.floor;
            let gap = floor.map_or(f32::INFINITY, |s| pose.pos.y - s.height);
            let sensed = gap <= drive.material_reach(r.in_range);
            r.in_range = sensed;
            if let Some(s) = floor.filter(|_| sensed) {
                let (linear, angular) = step.velocities(s.body);
                let mobile = step.inverse_mass(s.body) > 0.0;
                let point = if mobile { Vec3::new(pose.pos.x, s.height, pose.pos.z) } else { s.point };
                r.floor_offset = point - step.centre(s.body);
                r.floor_velocity = linear + angular.cross(r.floor_offset);
                // impulse-transfer: 40 free-plate endpoints fit the velocity at
                // the root's vertical projection, held for this frame. Refreshing
                // it every tick missed the rider speed by up to 0.749 stud/s.
                if mobile && new_sample || r.floor_part != Some(s.part) {
                    r.planar_floor_velocity = r.floor_velocity;
                }
            }
            r.relative = v - r.floor_velocity;
            let drive_relative = drive_v - r.floor_velocity;
            // At spawn, the same downward spring as a lowered HipHeight acts on a
            // sensed floor. The R6 corner walk started 0.2 stud high and reached
            // -4.541458 studs/s on its first three-tick sample. An airborne landing
            // still follows gravity until the support height itself is crossed.
            if !r.feedback.sampled && drive.state == RUNNING && sensed && lift < 0.0 {
                r.lowering = floor.map(|s| s.part);
            }
            // Rising from an impulse can release the support row. During a HipHeight rise the
            // suspension can brake the upward speed it applied on its preceding tick.
            let lowering = r.lowering.is_some() && floor.map(|s| s.part) == r.lowering && lift < 0.0 && !r.launch_pending;
            if !lowering { r.lowering = None; }
            // A supported rider raised above the target can coast or be pulled
            // back on this tick. The direct-write and lowered-floor controls
            // agree. Larger HipHeight changes keep their existing suspension.
            let above_target = (isolated_floor || ledge) && sensed && lift < 0.0;
            let lowering = if above_target { motion::pulls_down(lift, drive_relative.y, drive.clearance, step.dt) } else { lowering };
            // In walking/other both roots kept ground traction while a side
            // contact gave them small positive vertical speeds. A loaded spring
            // can still push up as it approaches its target. A launch or a large
            // external upward impulse separates the rider from the floor.
            let loaded = motion::spring_acceleration(lift, drive_relative.y) >= -drive.gravity;
            let retained = r.support_speed.is_some() && floor.is_some_and(|s| Some(s.part) == r.floor_part);
            // state-transitions/disable-Landed sensed Brick in Freefall and fell
            // below 1.7 studs of clearance. The other two disabled-state controls
            // settled at three studs in Running or Landed on the same catch floor.
            let suspended = !matches!(drive.state, FREEFALL | GETTING_UP | FLYING) && if above_target { lowering } else {
                drive.can_support && floor.is_some() && (lift >= -motion::SUPPORT_SLOP || lowering || retained && loaded) && !r.launch_pending && drive.state != JUMPING
                    && (loaded || drive_relative.y <= motion::REST_SPEED || r.support_speed.is_some_and(|last| drive_relative.y <= last + motion::REST_SPEED) || lowering && r.onset)
            };
            // In rig-comparison both roles expose the material for the root's
            // starting height on the frame, including on the way up through a jump.
            if new_sample {
                r.material_frame = Some(step.state.sched.frame);
                let material_floor = observation.floor.filter(|s| pose.pos.y - s.height <= drive.material_reach(previous_floor.is_some()));
                r.sensed_floor = material_floor.map(|s| s.part);
                r.floor = material_floor.filter(|_| drive.state != DEAD).and_then(|s| s.material);
                // In 13 decisive rig-comparison/vertical-reach intervals the
                // stronger speed brake acted on the first full Running sample
                // below the target, after Air. Short rises that kept their floor
                // continued using the ordinary spring.
                r.touchdown_brake = r.saw_air && r.floor.is_some() && gap <= drive.clearance && drive.state == RUNNING;
                if r.floor.is_none() { r.saw_air = true; }
                else if gap <= drive.clearance { r.saw_air = false; }
            }
            r.floor_part = floor.filter(|_| sensed).map(|s| s.part);
            if previous_floor != r.floor && !r.changed { changed.push(r.id); r.changed = true; }
            r.feedback.sampled = true;
            r.feedback.seat = floor.filter(|s| suspended && [names.seat, names.vehicle_seat].contains(&step.state.dom.at(s.part).class)).map(|s| s.part);
            // A flight can enter this frame descending and leave it rebounding.
            // Remember the approach until the state step can see the exit speed.
            if drive.state != FLYING || new_sample {
                r.feedback.ground = sensed && (suspended || r.relative.y <= motion::REST_SPEED);
                // The state step reads the completed position. The sensor
                // used by this motor still has the start-of-tick pose.
                if drive.state == FREEFALL && !sensed && r.relative.y < 0.0
                    && floor.is_some_and(|s| s.normal == Vec3::Y && step.inverse_mass(s.body) == 0.0) {
                    let end = gap + (drive_v.y - drive.gravity * step.dt) * step.dt;
                    r.feedback.ground = end <= drive.material_reach(false);
                }
            }
            // external-forces/impulse-ledge lost Concrete at PH51 and entered
            // Freefall at PH57. Its spring had already let go at PH49.
            r.feedback.airborne = if sensed || suspended { 0.0 } else { r.feedback.airborne + step.dt };
            // Ragdoll recovery samples the incoming speed. A contact later in
            // this interval can already have stopped the falling limbs.
            if drive.state != RAGDOLL || new_sample {
                r.feedback.speed = v.length();
                r.feedback.spin = spin.length();
            }
            if !drive.driven() {
                r.support_speed = None;
                continue;
            }
            if step.inverse_mass(body) == 0.0 { continue; }
            let mass = step.mass(body);
            if r.swims() {
                r.support_speed = None;
                r.root_arm = pose.rot.transpose() * (pose.pos - step.centre(body));
                let tick = step.fine_tick();
                let jumps = step.state.humanoids.jumps(r.id);
                if jumps && r.pushed.is_none() {
                    r.pushed = Some(tick);
                    pushes.push(r.id);
                }
                let jumps = jumps && r.pushed == Some(tick);
                swim::emit(step, rows, r, body, pose, mass, jumps);
                for row in &mut rows[first_row..] { row.mechanism = Some(r.id); }
                continue;
            }
            let contact = step.has_contact_candidate(body);
            let mut walking_off = false;
            if drive.state == CLIMBING && let Some(ladder) = ladder {
                // climbing: 5.6, 11.2 and 16.8 at WalkSpeed 8, 16 and 24. Across four
                // ticks 10.3924026 approached 11.2 to 11.1840296. A three-tick stop
                // left 0.5906249 of the initial 11.2 studs/s.
                let offset = pose.pos - step.centre(ladder.body);
                let (linear, angular) = step.velocities(ladder.body);
                let relative = drive_v - (linear + angular.cross(offset));
                let along = drive.walk.scaled().dot(ladder.toward);
                // In both climbing/away takes the first return to Concrete turned
                // the rig and drove it outward at WalkSpeed while still Climbing.
                // The next sample retained 0.375 of its vertical error per tick.
                walking_off = sensed && along < 0.0;
                let wanted = if walking_off { 0.0 } else { 0.7 * drive.speed * along };
                let speed = relative.y + (wanted - relative.y) * (150.0 * step.dt).min(1.0);
                // In climbing/ladder-2 the head hit an anchored rung. A free
                // tick called for +8.60957 studs/s including gravity support,
                // while the measured non-gravity change was only +2.78218.
                // Leave the contact solver free to oppose the sampled drive.
                let limits = if contact && step.inverse_mass(ladder.body) == 0.0 {
                    let effort = mass * (speed - relative.y + drive.gravity * step.dt);
                    [effort.min(0.0), effort.max(0.0)]
                } else { [f32::NEG_INFINITY, f32::INFINITY] };
                rows.push(Row::point([ladder.body, body], [offset, Vec3::ZERO], Vec3::Y,
                    speed + (v.y - drive_v.y), limits));
                self.supports.push((body, ladder.body));
                if step.inverse_mass(ladder.body) != 0.0 { count_drive(&mut self.uses, self.generation, ladder.body); }
                r.support_speed = None;
                if !walking_off {
                    // Reacquiring the truss in the air braked the inward speed from
                    // -16 to -13.617 and -11.829 over four and three ticks (143/s).
                    let planar = Vec3::new(relative.x, 0.0, relative.z);
                    let acceleration = floor.filter(|_| sensed).map_or(motion::AIR_ACCELERATION, |s| motion::traction(s.friction, mass));
                    let target = motion::drive_speed(planar, Vec3::ZERO, acceleration, step.dt);
                    for axis in [Vec3::X, Vec3::Z] {
                        let effort = (target - planar).dot(axis) * mass;
                        let limits = if incoming.is_some() { [effort, effort] } else { [effort.min(0.0), effort.max(0.0)] };
                        rows.push(Row::point([ladder.body, body], [offset, Vec3::ZERO], axis, (target + (v - drive_v)).dot(axis), limits));
                    }
                    let tilt = pose.rot.y_axis.cross(Vec3::Y);
                    let restore = motion::upright_speed(tilt, drive_spin, true, step.dt, decay[0]);
                    if contact || incoming.is_some() {
                        contact_torque(rows, step, body, restore, None, drive_spin * decay[0]);
                    } else {
                        for axis in [Vec3::X, Vec3::Z] { rows.push(single_angular(body, axis, restore.dot(axis))); }
                    }
                    for row in &mut rows[first_row..] { row.mechanism = Some(r.id); }
                    continue;
                }
            }
            // On descent the foot rays can acquire an anchored floor a
            // pair before the root reaches its target clearance. The
            // unloaded spring still chooses when to integrate gravity.
            let landing = (drive.state == LANDED || drive.state == RUNNING && r.rate.until.is_some()) && drive_relative.y < 0.0
                && lift < 0.0 && sensed && step.uncoupled(body) && observation.clear && incoming.is_none()
                && floor.is_some_and(|s| s.normal == Vec3::Y && step.inverse_mass(s.body) == 0.0);
            let ground = floor.filter(|_| (suspended || landing) && !walking_off);
            // external-forces: at PH50 both idle and ledge rigs were rising at
            // +10.095 with vx 21.7542. Four ticks later the broad Concrete floor
            // braked to 5.59034, the lost ledge to 19.37087. Both still read Running.
            // Box-jump: traction resumes on the first Landed sample,
            // before the descending root compresses the suspension.
            let traction = ground.or_else(|| floor.filter(|_| (matches!(drive.state, RUNNING | LANDED) || walking_off) && sensed));
            let level = ground.is_some_and(|s| s.normal == Vec3::Y && step.velocities(s.body).1 == Vec3::ZERO);
            let isolated = incoming.is_none() && step.uncoupled(body) && observation.clear && level && ground.is_some_and(|s| step.inverse_mass(s.body) == 0.0);
            let conveyor = isolated && (r.floor_velocity != Vec3::ZERO || r.planar_floor_velocity != Vec3::ZERO);
            let mobile_floor = traction.filter(|s| step.inverse_mass(s.body) != 0.0);
            let mut width = 1;
            let mut motor = None;
            let fast = drive.walk.velocity(drive.speed).length() >= translation::FINE_SPEED;
            if new_sample {
                // The last Running spring sample determines next frame's
                // rate. R15 promotes after a large lift even at 4.90 studs/s,
                // while jump-gravity stays paired at 5.51 with less compression.
                let airborne = drive.state != RUNNING || r.floor.is_none();
                r.rate.fine = airborne || fast || r.rate.lift > 0.2;
                r.rate.brake = !r.onset && drive.state == RUNNING && lift > 0.06;
                if airborne { r.rate.lift = 0.0; }
            }
            if ground.is_none() && r.rate.fine && step.pairs_rider(body) {
                r.rate.width(step.fine_tick(), true);
            }
            if let Some(s) = mobile_floor { count_drive(&mut self.uses, self.generation, s.body); }
            if let Some(s) = ground {
                let next_speed = |v: f32| if lowering {
                    motion::lowering_speed(lift, v, drive.clearance, drive.gravity, step.dt)
                } else if r.touchdown_brake && lift >= 0.0 {
                    motion::touchdown_speed(lift, v, step.dt)
                } else {
                    let speed = motion::support_speed(lift, v, step.dt);
                    // yaw-height-cadence: after a 0.20-stud rise at g=24, upward speed
                    // lost at most 0.4 per four ticks, even while the floor was sensed.
                    if isolated_floor && !ledge && lift >= 0.0 { speed.max(v - drive.gravity * step.dt) } else { speed }
                };
                if !isolated || isolated_floor || ledge
                    || !step.pairs_rider(body)
                    || drive.state != RUNNING || r.floor_velocity != Vec3::ZERO
                    || lift == 0.0 && drive_relative.y.abs() <= motion::REST_SPEED {
                    r.rise = None;
                }
                let walking = isolated && (translation.adaptive() || conveyor || r.rise.is_some()) && !ledge && !isolated_floor
                    && matches!(drive.state, RUNNING | LANDED) && step.pairs_rider(body)
                    && r.rate.impulse_frame != Some(step.state.sched.frame)
                    && (lift != 0.0 || r.rate.gravity.is_some() || r.rise.is_some() || r.rate.until.is_some() || drive.walk.scaled() != Vec3::ZERO
                        || drive_v.with_y(0.0) != Vec3::ZERO || conveyor || r.lowering.is_some()) && r.floor_velocity.y == 0.0;
                let target = if walking {
                    let yaw_pair = !drive.rotates || r.turning.walk_in_pairs(step.state.sched.frame, -pose.rot.z_axis, drive.walk.direction);
                    if yaw_pair && step.fine_tick() >= r.rise.unwrap_or(0) {
                        width = r.rate.width(step.fine_tick(), r.rate.fine);
                    }
                    if width != 0 && drive.state == RUNNING { r.rate.lift = lift; }
                    let gravity = if width == 0 { drive.gravity } else { r.rate.gravity.take().unwrap_or(drive.gravity) };
                    let speed = motion::spring_step(lift, drive_relative.y, drive, mass, step.dt, width, r.rate.brake, gravity);
                    motor = Some(speed);
                    speed
                } else if r.onset && !isolated_floor && step.pairs_rider(body) {
                    // standing-onset: hold position for two velocity ticks and integrate
                    // their final speed over both intervals, on the first moving frame only.
                    r.pair_speed.take().unwrap_or_else(|| {
                        let first = next_speed(drive_relative.y);
                        let second = next_speed(first);
                        r.pair_speed = Some(second);
                        second
                    })
                } else { next_speed(drive_relative.y) };
                r.support_speed = Some(target);
                let mut limits = [f32::NEG_INFINITY, f32::INFINITY];
                let target = if incoming.is_some() {
                    // In both external-forces takes, a grounded +15 Y impulse
                    // retained its speed for two ticks. The sampled support
                    // still balanced gravity during that first physical group.
                    let change = target - drive_relative.y;
                    if step.inverse_mass(s.body) == 0.0 {
                        let effort = mass * (change + drive.gravity * step.dt);
                        limits = [effort, effort];
                    }
                    r.relative.y + change
                } else { target };
                rows.push(floor_row(step, body, s, Vec3::Y, target, limits));
                self.supports.push((body, s.body));
            } else {
                r.rate.gravity = None;
                r.support_speed = None;
                r.rise = None;
            }
            if r.launch_pending {
                if r.jumped_from_climb {
                    // truss-release: 84 launches on two faces preserved the tangent
                    // velocity. The impulse points halfway up and back from the root,
                    // including when the root is yawed away from the truss normal.
                    let back = pose.rot.z_axis;
                    let horizontal = Vec3::new(back.x, 0.0, back.z).normalize_or_zero();
                    let axis = (Vec3::Y + horizontal).normalize();
                    let target = drive.launch + drive.gravity * step.dt;
                    let impulse = (target - drive_v.dot(axis)) * mass;
                    rows.push(single_linear(body, axis, target, [impulse, impulse]));
                    r.launch_pending = false;
                } else {
                    // A force rounded just below the requested launch can
                    // leave a second upward impulse. Once the target is met,
                    // gravity must not re-arm the jump on the following tick.
                    let gap = drive.launch + r.floor_velocity.y - drive_v.y;
                    r.launch_pending = gap > 1e-6;
                    if r.launch_pending {
                        let weight = drive.gravity * mass;
                        let lift = (gap / step.dt + weight / mass) * mass;
                        let target = v.y + ((lift - weight) * step.dt) * step.inverse_mass(body);
                        rows.push(single_linear(body, Vec3::Y, target, [0.0, f32::INFINITY]));
                    }
                }
            }
            let walk_normal = traction.map_or(Vec3::Y, |s| r.walk_plane.map_or(s.normal, |p| p.normal));
            let desired = motion::walk_velocity(drive.walk, drive.speed, walk_normal, drive.slope_cos);
            let relative = if conveyor { drive_v } else if mobile_floor.is_some() { drive_v - r.planar_floor_velocity }
                else if traction.is_some() { drive_relative } else { drive_v };
            let current = Vec3::new(relative.x, 0.0, relative.z);
            let flat = Vec3::new(desired.x, 0.0, desired.z);
            let goal = if conveyor { flat + r.planar_floor_velocity.with_y(0.0) } else { flat };
            // traction-inertia: horizontal acceleration scales with assembly mass and
            // mixed friction, with the same coefficient at all three Workspace gravities.
            let acceleration = traction.map_or(motion::AIR_ACCELERATION, |s| motion::traction(s.friction, mass));
            let target = if walk_normal == Vec3::Y && incoming.is_none() && mobile_floor.is_none() && !contact {
                motion::planar_step(current, goal, acceleration, mass, step.dt, width)
            } else { (0..width).fold(current, |v, _| motion::drive_speed(v, flat, acceleration, step.dt)) };
            let cap = mass * acceleration * step.dt * width as f32;
            let linear = motor.map(|speed| target.with_y(speed));
            let planar_axes: &[Vec3] = if r.jumped_from_climb { &[] } else { &[Vec3::X, Vec3::Z] };
            for &axis in planar_axes {
                let speed = target.dot(axis);
                if isolated && speed == current.dot(axis) { self.redundant.push((rows.len(), body)); }
                // wall-oblique: on the smooth wall the sustained tangential loss
                // was 0.04250–0.04251 studs/s, the mixed wall friction times the
                // requested normal speed. Bound each component by the walking
                // impulse computed before contacts, including at a zero speed error.
                let effort = (speed - current.dot(axis)) * mass;
                let limits = if incoming.is_some() || mobile_floor.is_some() {
                    // A running +16 X rig received +32 Z and ended the frame at
                    // +16 X / +23.9181 Z. Only the last two ticks braked the push.
                    [effort, effort]
                } else if contact {
                    [effort.min(0.0), effort.max(0.0)]
                } else { [-cap, cap] };
                rows.push(match traction {
                    Some(_) if conveyor => single_linear(body, axis, speed, limits),
                    Some(s) => {
                        let mut row = floor_row(step, body, s, axis, speed, limits);
                        // impulse-transfer: across 40 free-plate samples with
                        // either mass, the plate took 10% of the opposing planar
                        // impulse. A vertical kick left it at rest.
                        if mobile_floor.is_some() {
                            row.jacobian[0].linear *= 0.1;
                            row.jacobian[0].angular = r.floor_offset.cross(row.jacobian[0].linear);
                        }
                        row
                    }
                    None => single_linear(body, axis, speed, limits),
                });
            }
            let tilt = pose.rot.y_axis.cross(Vec3::Y);
            let supported = ground.is_some() || drive.state == CLIMBING;
            let restore = motion::upright_speed(tilt, drive_spin, supported, step.dt, decay[0]);
            let upright = isolated && tilt == Vec3::ZERO && spin.x == 0.0 && spin.z == 0.0 && step.upright_principal_axis(body);
            let heading = flat.normalize_or_zero();
            let servo = drive.rotates && drive.walk.face.is_none() && translation.adaptive()
                && (motor.is_some() || matches!(drive.state, JUMPING | FREEFALL | LANDED) && step.uncoupled(body) && incoming.is_none())
                && motion::upright_axis(pose.rot.y_axis, drive_spin, step.inverse_inertia(body).y_axis);
            let mut direct_yaw = None;
            let (yaw, yaw_rest) = if drive.state == JUMPING {
                // In both matched-rig jumps the launch frame retained its prior spin,
                // subject only to CORE's free angular decay. The air motor resumed one frame later.
                if servo && drive_spin.y != 0.0 {
                    let moment = step.angular_impulse(body, Vec3::Y).y;
                    let inverse = step.inverse_inertia(body).y_axis.y;
                    let spin = if new_sample { (drive_spin.y * moment) * inverse } else { drive_spin.y };
                    direct_yaw = Some(spin * ((0.95_f32.powf(step.dt) * inverse) * moment));
                }
                (None, false)
            } else if let Some(turn) = drive.walk.face.filter(|_| drive.rotates) {
                let angle = motion::camera_turn(turn, supported);
                let target = r.turning.speed(step.state.sched.frame, angle, drive_spin.y, step.dt, false, decay);
                (Some(target), angle == 0.0 && r.turning.can_skip_straight())
            } else if servo && (heading != Vec3::ZERO || drive_spin.y != 0.0 && r.turning.has_heading()) {
                let angle = motion::heading_error(-pose.rot.z_axis, drive.walk.direction);
                let angle = if drive.state == FREEFALL { angle.clamp(-1.0, 1.0) } else { angle };
                let inertia = (step.angular_impulse(body, Vec3::Y).y, step.inverse_inertia(body).y_axis.y);
                let speed = r.turning.motor(step.state.sched.frame, angle, drive_spin.y, (width, step.dt), inertia);
                direct_yaw = Some(speed);
                (Some(speed), angle == 0.0 && r.turning.can_skip_straight())
            } else if drive.rotates && (heading != Vec3::ZERO || walk_pairs.is_some() && r.turning.has_heading() && drive_spin.y != 0.0) {
                let forward = -pose.rot.z_axis;
                // speed-change-and-height-return: with no further heading request,
                // yaw decayed from -2.566746 to -0.296766 over four fine ticks.
                let angle = if heading == Vec3::ZERO { 0.0 } else { forward.cross(heading).y.atan2(forward.dot(heading)) };
                let paired = walk_pairs.unwrap_or(width != 1 || drive.state == RUNNING && level && r.relative.y.abs() <= motion::REST_SPEED && !r.onset);
                let target = r.turning.speed(step.state.sched.frame, angle, drive_spin.y, step.dt, paired, decay);
                (Some(target), angle == 0.0 && r.turning.can_skip_straight())
            } else {
                r.turning.reset();
                ((drive_spin.y != 0.0).then_some(0.0), drive_spin.y == 0.0)
            };
            // Even when the yaw motor is idle, an upright suspension
            // publishes its root after each nonempty velocity group.
            if linear.is_some() && upright && yaw_rest && spin.y == 0.0 && direct_yaw.is_none() { direct_yaw = Some(0.0); }
            if linear.is_some() || direct_yaw.is_some() {
                advances.push(in_engine::Advance { body, width, linear, yaw: direct_yaw, launch: new_sample && drive.state == JUMPING });
            }
            if contact || incoming.is_some() {
                contact_torque(rows, step, body, restore, yaw, drive_spin * decay[0]);
            } else {
                for axis in [Vec3::X, Vec3::Z] {
                    if upright { self.redundant.push((rows.len(), body)); }
                    rows.push(single_angular(body, axis, restore.dot(axis)));
                }
                if let Some(target) = yaw { rows.push(single_angular(body, Vec3::Y, target)); }
            }
            if first && !trial && r.input_frame != step.state.sched.frame && drive.state == RUNNING
                && upright && yaw_rest && spin == Vec3::ZERO && pose.rot.y_axis == Vec3::Y
                && current == flat && r.relative.y.abs() <= motion::REST_SPEED && r.floor_velocity == Vec3::ZERO
                && r.support_speed.is_some() && r.lowering.is_none() && !r.onset && r.pair_speed.is_none()
                && r.feedback.seat.is_none() && ladder.is_none() && drive.walk.face.is_none()
                && let Some(s) = ground {
                steady.riders.push(steady::Rider { body, root: drive.root, floor: s.part, size: drive.size, reach, width,
                    turning: (drive.rotates && heading != Vec3::ZERO).then_some(slots[id.index as usize]) });
            }
            if walkers.check && let Some(floor) = walkers.mixed.floor(body).or_else(|| walkers.slices.floor(index)) {
                assert_eq!(self.uses[body], (self.generation, 1));
                assert_eq!(self.supports.last(), Some(&(body, floor)));
            }
            for row in &mut rows[first_row..] { row.mechanism = Some(r.id); }
        }
        // A second humanoid can stand on this rig across a gap, or share its
        // assembly. Retain the complete motor for either form of coupling.
        if first { steady.riders.retain(|r| self.uses[r.body].1 == 1); }
        advances.retain(|a| self.uses[a.body].1 == 1);
        let can_wake_support = self.supports.iter().any(|&(_, floor)| step.inverse_mass(floor) > 0.0 && !step.awake(floor));
        if !self.redundant.is_empty() && !steady.ordinary_rows() && !can_wake_support {
            let mut candidates = self.redundant.iter().copied().peekable();
            let mut write = start;
            for read in start..rows.len() {
                if let Some((_, body)) = candidates.next_if(|(index, _)| *index == read)
                    && self.uses[body].1 == 1 { continue; }
                if read != write { rows[write] = rows[read]; }
                write += 1;
            }
            rows.truncate(write);
        }
    }

    fn supports(&self) -> &[(BodyId, BodyId)] { &self.supports }

}

fn floor_row(step: &Step<'_>, body: BodyId, floor: Surface, axis: Vec3, target: f32, limits: [f32; 2]) -> Row {
    Row::point([floor.body, body], [floor.point - step.centre(floor.body), Vec3::ZERO], axis, target, limits)
}

fn single_linear(body: BodyId, axis: Vec3, target: f32, limits: [f32; 2]) -> Row {
    Row::single(body, Jacobian { linear: axis, angular: Vec3::ZERO }, target, limits)
}

#[doc(hidden)]
pub fn single_angular(body: BodyId, axis: Vec3, target: f32) -> Row {
    Row::single(body, Jacobian { linear: Vec3::ZERO, angular: axis }, target, [f32::NEG_INFINITY, f32::INFINITY])
}

// In wall-oblique both rotating rigs turned from their input heading of −63.42°
// to about −90° against either wall. Apply the torque that produces the free
// servo response. A contact can add its own angular impulse in the same solve.
fn contact_torque(rows: &mut Vec<Row>, step: &Step<'_>, body: BodyId, upright: Vec3, yaw: Option<f32>, free_spin: Vec3) {
    let target = Vec3::new(upright.x, yaw.unwrap_or(free_spin.y), upright.z);
    torque(rows, step, body, target - free_spin);
}

/// The impulse that turns the body's spin by `change`, whatever else acts on it.
fn torque(rows: &mut Vec<Row>, step: &Step<'_>, body: BodyId, change: Vec3) {
    let impulse = step.angular_impulse(body, change);
    let magnitude = impulse.length();
    if magnitude > 0.0 && magnitude.is_finite() {
        let axis = Jacobian { linear: Vec3::ZERO, angular: impulse / magnitude };
        rows.push(Row::single(body, axis, 0.0, [magnitude, magnitude]));
    }
}

pub(in crate::world) fn install(engine: &Rc<Engine>) -> Option<Handle> {
    seat::install(engine);
    scale::install(engine);
    let controls = Rc::new(RefCell::new(Controllers { names: Names::new(&engine.reflection)?, rigs: Vec::new(), slots: Vec::new(),
        holders: Vec::new(), activity: activity::Activity::default(), changed: Vec::new(), pushes: Vec::new(), advances: Vec::new(),
        walkers: walk::Batch::new(),
        steady: steady::Steady::new(), translation: translation::Groups::new(engine),
    }));
    let humanoid = engine.reflection.class_id("Humanoid")?;
    for (name, relative) in [("GetMoveVelocity", false), ("GetRelativeVelocityAtFloor", true)] {
        let method_name = engine.reflection.name_id(name)?;
        let drivers = controls.clone();
        engine.behaviors.borrow_mut().add_method(humanoid, method_name, crate::services::method(move |lua, engine, id, _| {
            let state = engine.state.borrow();
            let drivers = drivers.borrow();
            // Creator Hub Humanoid: retain the last floor's point velocity in flight.
            let v = drivers.index(id).map_or(Vec3::ZERO, |i| {
                let rig = &drivers.rigs[i];
                if relative {
                    if state.dom.get(rig.drive.root).is_none() { return Vec3::ZERO; }
                    let v = state.dom.raw_get(rig.drive.root, drivers.names.velocity).and_then(frame::vector_of).unwrap_or_default();
                    rig.relative_velocity(&state, &drivers.names, v)
                } else { rig.drive.walk.velocity(rig.drive.speed) }
            });
            Ok(crate::lua::values([crate::lua::convert::to_lua(lua, engine, &frame::vector_value(v))?]))
        }));
    }
    rows::register(engine, Motors { controls: controls.clone(), supports: Vec::new(), redundant: Vec::new(), uses: Vec::new(), generation: 0 });
    let properties: Vec<_> = ["RigType", "HipHeight", "WalkSpeed", "AutoRotate", "MaxSlopeAngle",
        "UseJumpPower", "JumpPower", "JumpHeight", "Gravity"].iter().filter_map(|s| engine.reflection.name_id(s)).collect();
    let gravity = controls.borrow().names.gravity;
    let cache = controls.clone();
    let watched = properties.clone();
    // Both rig observers reject quiet writes.
    engine.hooks.borrow_mut().add_non_motion_hook(&properties, Box::new(move |state, id, name| {
        if state.quiet_write || !watched.contains(&name) { return; }
        let mut drivers = cache.borrow_mut();
        if name == gravity {
            let current = state.dom.number(id, name).unwrap_or(196.2) as f32;
            for rig in &mut drivers.rigs {
                rig.rate.gravity.get_or_insert(rig.drive.gravity);
                rig.drive.gravity = current;
                rig.settings_dirty = true;
            }
        } else if let Some(i) = drivers.index(id) {
            drivers.rigs[i].settings_dirty = true;
        }
    }));
    let reflection = engine.reflection.clone();
    let part = reflection.class_id("BasePart")?;
    let cache = controls.clone();
    let watched: Vec<_> = ["Name", "Size", "CollisionGroup", "CollisionGroupId"]
        .iter().filter_map(|s| reflection.name_id(s)).collect();
    let property_names = watched.clone();
    // A quiet write never invalidates the rig holder.
    engine.hooks.borrow_mut().add_non_motion_hook(&watched, Box::new(move |state, id, name| {
        if !state.quiet_write && property_names.contains(&name)
            && let Some(obj) = state.dom.get(id) && reflection.class(obj.class).is_a(part) {
            cache.borrow_mut().invalidate_holder(state, obj.parent);
            if name == crate::K::Name as NameId {
                crate::world::humanoid::limb_renamed(state, id);
            }
        }
    }));
    let reflection = engine.reflection.clone();
    let owner = Rc::downgrade(engine);
    let cache = controls.clone();
    engine.hooks.borrow_mut().hierarchy_changed.push(Box::new(move |state, id, old, new| {
        let Some(obj) = state.dom.get(id) else { return };
        if obj.class == humanoid && old.is_some() && old != new {
            cache.borrow_mut().release(state, id);
            for holder in [old, new].into_iter().flatten() {
                crate::world::humanoid::limbs_reset(state, holder);
            }
        } else if reflection.class(obj.class).is_a(part) {
            let mut drivers = cache.borrow_mut();
            drivers.invalidate_holder(state, old);
            drivers.invalidate_holder(state, new);
            drop(drivers);
            if let Some(engine) = owner.upgrade() {
                crate::world::humanoid::limb_moved(&engine, state, id, old, new);
            }
        }
        if let Some(engine) = owner.upgrade() {
            crate::world::humanoid::take_limbs(&engine, state);
        }
    }));
    Some(controls)
}

pub(in crate::world) enum SpeedReport { Change, EnterDrive, State(u8) }

/// speed-events measured these signals after Heartbeat and before Stepped. Reads
/// inside the callback saw the current root and support velocities, including a
/// conveyor's newly assigned velocity while the rider was still stationary.
pub(in crate::world) fn speed_event(state: &mut State, id: InstanceId, report: SpeedReport) -> bool {
    let Some(handle) = &state.humanoids.control else { return false };
    let reading = {
        let mut controls = handle.borrow_mut();
        let Some(i) = controls.index(id) else { return false };
        let Controllers { names, rigs, .. } = &mut *controls;
        let r = &mut rigs[i];
        let kind = match report { SpeedReport::Change => r.drive.state, SpeedReport::EnterDrive => RUNNING, SpeedReport::State(s) => s };
        if !matches!(kind, RUNNING | CLIMBING | SWIMMING) || state.dom.get(r.drive.root).is_none() { return false; }
        let v = state.dom.raw_get(r.drive.root, names.velocity).and_then(frame::vector_of).unwrap_or_default();
        let (event, speed) = if kind == CLIMBING {
            (names.climbing, v.y)
        } else if kind == SWIMMING {
            // (the root's own speed, which a turning body's centre doesn't have: 10.99 a frame after a Move the centre was at 7.22)
            let read = |name| state.dom.raw_get(r.drive.root, name).and_then(frame::vector_of).unwrap_or_default();
            let turn = frame::affine_of(state.dom.raw_get(r.drive.root, names.cframe)).matrix3;
            (names.swimming, (v + read(names.angular_velocity).cross((turn * glam::Vec3A::from(r.root_arm)).into())).length())
        } else {
            let relative = r.relative_velocity(state, names, v);
            (names.running, relative.x.hypot(relative.z))
        };
        let filtered = if speed.abs() < 0.5 { 0.0 } else { speed };
        let previous = if matches!(report, SpeedReport::EnterDrive) { 0.0 } else { r.reported_speed };
        let forced = matches!(report, SpeedReport::State(_));
        if !forced && (filtered - previous).abs() <= 0.05 * previous.abs() { return true; }
        r.reported_speed = filtered;
        (event, if forced { speed } else { filtered })
    };
    if instance::has_event_handlers(state, id, reading.0) {
        instance::fire_event(state, id, reading.0, vec![Value::Number(reading.1 as f64)]);
    }
    true
}

/// Each rig's root, how far its floor sensor reaches down from there and to any side (a ladder's and a step's reach with it), and the
/// velocity it is told to walk at.
pub(super) fn sensors(state: &State, mut visit: impl FnMut(InstanceId, f32, f32, Vec3)) {
    let Some(control) = &state.humanoids.control else { return };
    for Rig { drive, .. } in &control.borrow().rigs {
        visit(drive.root, drive.material_reach(true).max(drive.clearance), Footprint::radius(drive.size * 0.5) + climb::reach(drive.is_r15, true), drive.walk.velocity(drive.speed));
    }
}

/// FloorMaterial is sensed in each world. The server also owns contact seating for remote riders.
pub(in crate::world) fn observe_floor(engine: &Engine, state: &mut State, id: InstanceId, root: InstanceId,
    is_r15: bool, legs: [Option<InstanceId>; 2]) -> Option<InstanceId> {
    let control = state.humanoids.control.clone()?;
    let control = control.borrow();
    let names = &control.names;
    let pose_name = state.physics.as_deref()?.names.shape.cframe;
    let pose = frame::affine_of(state.dom.raw_get(root, pose_name));
    let pose = Pose { pos: pose.translation.into(), rot: pose.matrix3.into() };
    let size = |part| state.dom.raw_get(part, names.size).and_then(frame::vector_of).unwrap_or(Vec3::ZERO);
    let root_size = size(root);
    let clearance = motion::clearance(root_size.y, state.dom.number(id, names.hip).unwrap_or(0.0) as f32, legs.map(|p| p.map_or(0.0, |p| size(p).y)));
    let tracking = state.dom.raw_get(id, names.floor).and_then(Value::as_enum).is_some_and(|m| m != names.air);
    let reach = material_reach(is_r15, tracking, clearance, root_size.y);
    let State { physics, terrain, .. } = &mut *state;
    if let Some(scene) = physics { scene.terrain.ask(terrain, root, pose.pos, reach, Footprint::radius(root_size * 0.5)); }
    let scene = state.physics.as_deref()?;
    let schedule = rows::Schedule { first: scene.clock.next, count: 0, slice: 0, frame_dt: 0.0 };
    let step = Step::new(state, &scene.bodies, &scene.broad, &scene.sources.world_clock, &scene.sources.invalid_rotations, schedule);
    let body = step.body(root).map_or(super::broad::GeometryOwner::World(engine.world().workspace), super::broad::GeometryOwner::Body);
    let sensor = Sensor { pair_margin: false, group: super::group_index(state, root, names.group).map_or(0, |g| 1 << g),
        material_name: names.material, truss: names.truss };
    let footprint = Footprint::from_pose(pose, root_size, reach, 0.0);
    let floor = footprint.sense(&step, body, sensor, Vec3::ZERO, false, false, false).floor;
    let machine = state_machine::state_now(state, &engine.reflection, id);
    let material = floor.filter(|_| machine != Some(DEAD)).and_then(|s| s.material).unwrap_or(names.air);
    let seat = floor.filter(|s| pose.pos.y - s.height <= clearance + 0.00001
        && matches!(machine, Some(RUNNING | LANDED | FREEFALL))
        && [names.seat, names.vehicle_seat].contains(&state.dom.at(s.part).class)).map(|s| s.part);
    set_floor_material(state, &engine.reflection, id, names.floor, material);
    seat
}

fn set_floor_material(state: &mut State, reflection: &Reflection, id: InstanceId, name: NameId, material: EnumItemId) {
    if state.dom.get(id).is_some() && state.dom.raw_get(id, name).and_then(Value::as_enum) != Some(material) {
        state.dom.exchange(id, name, Value::EnumItem(material));
        instance::fire_computed_changed(state, reflection, id, name);
    }
}

pub(in crate::world) fn death_floor(state: &mut State, reflection: &Reflection, id: InstanceId, entering: bool) {
    let Some(handle) = state.humanoids.control.as_ref() else { return };
    let (name, value) = {
        let mut controls = handle.borrow_mut();
        let Some(i) = controls.index(id) else { return };
        let Controllers { names, rigs, .. } = &mut *controls;
        let r = &mut rigs[i];
        // dead-speed-reentry: the zero-health rig's three StateChanged callbacks
        // already read Air, Concrete, Air. The public state changes ahead of the
        // next physics interval; the underlying floor was sampled on the previous one.
        r.floor = if entering { None } else {
            r.sensed_floor.filter(|&p| state.dom.get(p).is_some())
                .and_then(|p| state.dom.raw_get(p, names.material).and_then(Value::as_enum))
        };
        (names.floor, r.floor.unwrap_or(names.air))
    };
    set_floor_material(state, reflection, id, name, value);
}

pub(super) fn publish(engine: &Engine) {
    let mut state = engine.state.borrow_mut();
    let Some(handle) = state.humanoids.control.clone() else { return };
    let mut controls = handle.borrow_mut();
    if let Some(scene) = &mut state.physics {
        controls.publish_resting(scene, engine.world().workspace);
    }
    let (floor_name, air) = (controls.names.floor, controls.names.air);
    while let Some(id) = controls.changed.pop() {
        let Some(i) = controls.index(id) else { continue };
        let rig = &mut controls.rigs[i];
        rig.changed = false;
        let material = rig.floor.unwrap_or(air);
        set_floor_material(&mut state, &engine.reflection, id, floor_name, material);
    }
}
