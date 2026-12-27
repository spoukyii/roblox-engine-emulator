//! What the crate `motion` has of `world::physics::controllers`, which itself is in `motion`

use super::*;
use glam::Vec3;

/// Methods of `Drive` that need what only this crate and those above it have
pub(crate) trait DriveInMotion: ::core::marker::Sized {
    fn emit(&self, step: &Step<'_>, rows: &mut Vec<Row>, body: &Body, links: &mut Vec<(BodyId, BodyId)>);
    /// Keeps the root's top along UpDirection and turns it to FacingDirection; with none, stops its turning unless it `spins` on.
    #[allow(clippy::too_many_arguments)]
    fn upright(
        &self,
        step: &Step<'_>,
        rows: &mut Vec<Row>,
        body: &Body,
        balance: Turn,
        balances: Pace,
        turn: Turn,
        turns: Pace,
        spins: bool,
    );
}

impl DriveInMotion for Drive {
    fn emit(&self, step: &Step<'_>, rows: &mut Vec<Row>, body: &Body, links: &mut Vec<(BodyId, BodyId)>) {
        let (root_up, look) = (body.rot.y_axis, -body.rot.z_axis);
        let up = self.up;
        match self.control {
            Control::Ground { surface, offset, half, gain, loss, friction, gravity, balance, turn } => {
                let Some((point, normal, carried, floor)) = surface.now(step) else { return };
                let slope = normal.dot(up);
                if slope <= 0.0 { return; }
                // "If the root part is below this offset from the ground, a force is applied to raise up to this height. If it's
                // above, nothing happens": the push only stops a fall at the offset.
                // The offset counts from the root's bottom (Studio 0.751, recording physics-probes/eng-phys/controllers/2026-12-17-053224-a536fc).
                let height = (body.position - point).dot(normal) / slope - part_sensor::half_height(&body.rot, half, up);
                // It comes to rest a hundredth of the offset lower, but one at the offset already stays there (recording
                // physics-probes/eng-phys/ground_offset/2026-12-17-060246-6fdfaa).
                let missing = offset * REST - height;
                // The support stops motion into the floor. Its two tangents below govern motion up and down slopes.
                let fall = if height > offset { slope * missing / body.dt } else { 0.0 };
                let bounds = [0.0, f32::INFINITY];
                let mut support = match floor {
                    Some(floor) => {
                        links.push((body.id, floor));
                        Row::point([floor, body.id], [point - step.centre(floor), Vec3::ZERO], normal, fall, bounds)
                    }
                    None => Row::single(body.id, Jacobian { linear: normal, angular: Vec3::ZERO }, fall + normal.dot(carried), bounds),
                };
                // Studio 0.751 raises even a stationary root in zero gravity without launching it.
                support.position_target = Some(slope * (missing / body.dt).clamp(0.0, RISE));
                rows.push(support);
                // (a root out of reach of its offset stands on nothing: no friction)
                if missing < -0.5 { return self.upright(step, rows, body, balance, GROUND_BALANCE, Turn { speed: turn, torque: f32::INFINITY }, GROUND_TURN, false); }
                // (as fast up or down a slope as on the level, and gaining speed with the square of the friction it stops with:
                // recording physics-probes/eng-phys/ground_speed/2026-12-17-063503-d4ce6e)
                let along = |v: Vec3| (v - up * (v.dot(normal) / slope)).normalize_or_zero() * v.length();
                let current = (body.linear - carried).reject_from_normalized(normal);
                let wanted = along(self.velocity);
                let rate = if self.velocity == Vec3::ZERO { loss } else { gain };
                let next = current + (wanted - current).clamp_length_max(if rate.is_finite() { rate * body.dt } else { f32::MAX });
                let side = normal.any_orthonormal_vector();
                let grip = if self.velocity == Vec3::ZERO { friction } else { friction * friction } * body.mass * gravity * normal.y.max(0.0);
                body.push_along(step, rows, &[side, normal.cross(side)], next + carried, grip);
                self.upright(step, rows, body, balance, GROUND_BALANCE, Turn { speed: turn, torque: f32::INFINITY }, GROUND_TURN, false);
            }
            Control::Air { force, coast, balance, turn, spin } => {
                let wanted = self.velocity.reject_from_normalized(up);
                if wanted != Vec3::ZERO || !coast {
                    let side = up.any_orthonormal_vector();
                    body.push_along(step, rows, &[side, up.cross(side)], wanted, force);
                }
                // A root at rest is not turned to FacingDirection: with no MovingDirection one that starts with a FacingDirection to
                // its side still looks ahead three seconds on, and with a MovingDirection 0.01 long it has turned (Studio 0.751,
                // recording physics-probes/eng-phys/controller_rules/2026-12-17-094229-e1d5e7).
                if self.velocity == Vec3::ZERO && body.linear.length_squared() < 1e-6 && body.spin.length_squared() < 1e-6 {
                    body.align(step, rows, body.rot.y_axis, up, balance, AIR_BALANCE);
                } else {
                    self.upright(step, rows, body, balance, AIR_BALANCE, turn, AIR_TURN, spin);
                }
            }
            Control::Climb { surface, force, balance } => {
                let Some((_, normal, carried, _)) = surface.now(step) else { return };
                // Moving level the way the root faces climbs, and the other way climbs down, as fast as MovingDirection is long with
                // its own height; across that goes sideways, and straight up or down goes nowhere (Studio 0.751, recording
                // physics-probes/eng-phys/climb_directions/2026-12-17-060246-cfac6b). It is the root's facing and not the surface's
                // that counts, and the root isn't turned to the surface: one turned 10 degrees from its truss climbs at
                // 1.4, 7.9, -0.2 and stays turned, and one set spinning is stopped (controller_rules/2026-12-17-085533-b4473f).
                let level = self.velocity.reject_from_normalized(up).normalize_or_zero() * self.velocity.length();
                let back = (-look).reject_from_normalized(up).try_normalize().unwrap_or(normal);
                let into = -level.dot(back);
                body.push_along(step, rows, &[Vec3::X, Vec3::Y, Vec3::Z], level + back * into + up * into + carried, force);
                body.align(step, rows, root_up, up, balance, CLIMB_BALANCE);
                body.push(rows, angular(body, up, 0.0, balance.torque));
            }
            Control::Swim { pitch, roll } => {
                // (with no MovingDirection it sinks as it would: recording physics-probes/eng-phys/swim_controller/2026-12-17-063503-ec8a23)
                if self.velocity != Vec3::ZERO { body.push_along(step, rows, &[Vec3::X, Vec3::Y, Vec3::Z], self.velocity, f32::INFINITY); }
                // It swims head first. Pitching brings its top along FacingDirection about its own X axis, and its right side to the
                // right of that about its own Z axis. Either leaves alone a goal that lies along its axis, so an upright root told to
                // face sideways stays as it is (the same recording, and fit_turns above). Rolling is about its own length, and brings
                // its right side level with its front down; the Roll properties limit that turn and the Pitch ones the other two,
                // whatever the reference says of the Z axis (recording physics-probes/eng-phys/swim_turns/2026-12-17-101753-06f1e5).
                let own = |v: Vec3| body.rot.transpose() * v;
                // (nor one straight behind it: an upright root told to face +Z only pitches, recording
                // physics-probes/eng-phys/swim_turning/2026-12-17-075127-263303)
                let angle = |x: f32, y: f32| if y.abs() > 1e-3 { y.atan2(x) } else { 0.0 };
                let (pitched, rolled, pitch) = self.facing.map_or((0.0, 0.0, pitch), |facing| {
                    let (top, right) = (own(facing), own(facing.cross(up)));
                    // Studio 0.751: a moving swimmer turns at 0.105 degrees but holds at 0.101.
                    // Brake both heading axes within tolerance, still subject to PitchMaxTorque.
                    if top.y >= 0.1_f32.to_radians().cos() {
                        return (0.0, 0.0, Turn { speed: f32::INFINITY, ..pitch });
                    }
                    (angle(top.y, top.z), angle(right.x, right.y), pitch)
                });
                let (tilted, back) = (body.rot.x_axis.dot(up), body.rot.z_axis.dot(up));
                let level = if tilted.abs() > 1e-3 { tilted.atan2(back) } else { 0.0 };
                let rolls = if level == 0.0 { Turn::RIGID } else { roll };
                for (axis, left, turn) in [(body.rot.x_axis, pitched, pitch), (body.rot.z_axis, rolled, pitch), (body.rot.y_axis, level, rolls)] {
                    body.push(rows, angular(body, axis, approach(left, body.spin.dot(axis), turn, SWIM, body.dt), turn.torque));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upright(&self, step: &Step<'_>, rows: &mut Vec<Row>, body: &Body, balance: Turn, balances: Pace, turn: Turn, turns: Pace, spins: bool) {
        body.align(step, rows, body.rot.y_axis, self.up, balance, balances);
        match self.facing {
            Some(facing) => body.turn(rows, self.up, -body.rot.z_axis, facing, turn, turns),
            None if !spins => body.push(rows, angular(body, self.up, 0.0, turn.torque)),
            None => {}
        }
    }
}
