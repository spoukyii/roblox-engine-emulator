//! What the crate `motion` has of `world::physics::humanoid::motion`, which itself is in `kinds`

use super::*;
use glam::Vec3;
use super::super::WalkInput;

/// standing-dimensions: either R6 leg can set the height. The R15 fixture's leg lengths
/// did not affect clearance; its positive HipHeight was measured for roots 1–4 studs tall.
#[doc(hidden)]
pub fn clearance(root_height: f32, hip: f32, legs: [f32; 2]) -> f32 {
    root_height * 0.5 + legs[0].max(legs[1]) + hip
}

// traction-inertia: the measured coefficient was unchanged at all three
// Workspace gravities. Traction always uses the standard gravitational scale.
const TRACTION_GRAVITY: f32 = 196.2;

pub(crate) fn traction(friction: f32, mass: f32) -> f32 { mass * TRACTION_GRAVITY * friction }

// The movement controller projects the heading, then normalizes it in
// the motor plane. Retain both roundings at diagonal speed boundaries.
pub(crate) fn planar_step(current: Vec3, goal: Vec3, limit: f32, mass: f32, dt: f32, width: usize) -> Vec3 {
    if width == 0 { return current; }
    let inverse = mass.recip();
    let target = goal.normalize_or_zero().normalize_or_zero() * goal.length();
    let force = |speed| {
        let a: Vec3 = (target - speed) * 150.0;
        let len = a.length();
        let effort = if len > limit { (a * len.recip()) * limit } else { a };
        effort * mass
    };
    let mut sum = force(current);
    if width == 2 { sum += force(current + (sum * inverse) * dt); }
    current + (sum * dt) * inverse
}

pub(crate) fn turn_decay(dt: f32) -> [f32; 2] {
    [dt, 2.0 * dt].map(crate::world::gravity::physical_spin_damping)
}

/// An isolated spring accumulates force over a pair at one height.
/// The inner velocity is a predictor. Only the combined impulse advances
/// the body, with the same reciprocal mass as the other motor axes.
pub(crate) fn spring_step(error: f32, velocity: f32, drive: super::super::Drive,
    mass: f32, dt: f32, width: usize, brake: bool, gravity: f32) -> f32 {
    if width == 0 { return velocity; }
    let g = gravity;
    let weight = mass * g;
    let force = |v: f32| {
        let a = spring_acceleration(error.max(-0.1 * drive.clearance), v);
        let a = if error < 0.0 {
            if a <= -(v / dt) { a.min(-g) } else { -g }
        } else if brake { a.max(-150.0 * v) } else { a };
        mass * (a + g)
    };
    let mut sum = force(velocity);
    // The inner predictor sees a gravity edit immediately. The force
    // and the committed impulse both retain the previous sample once.
    if width == 2 {
        let predicted = velocity + ((sum - mass * drive.gravity) * mass.recip()) * dt;
        // The two spring samples accumulate net forces. Convert that
        // sum back into the motor force before applying the one shared
        // gravity impulse. Dropping this round trip changes the raised
        // walking endpoints on the second pair.
        let net = (sum - weight) + (force(predicted) - weight);
        sum = net + 2.0 * weight;
    }
    velocity + ((sum - width as f32 * weight) * dt) * mass.recip()
}

#[doc(hidden)]
pub fn touchdown_speed(error: f32, relative: f32, dt: f32) -> f32 {
    relative + spring_acceleration(error, relative).max(-150.0 * relative) * dt
}

/// height-down: on a retained floor, dropping the setting pulled both supported rigs
/// down. At zero gravity the terminal speeds were -10.909 for T=4 and -8.1818 for T=3.
pub(crate) fn lowering_speed(error: f32, velocity: f32, target: f32, gravity: f32, dt: f32) -> f32 {
    let acceleration = spring_acceleration(error.max(-0.1 * target), velocity);
    velocity + acceleration.min(-gravity) * dt
}

/// support-return-boundary and velocity-rounding: compare accelerations before
/// integrating. At 6.923079013824463 stud/s the spring equalled the stopping
/// acceleration at five masses. Multiplying the velocity by 240 changes the tie.
pub(crate) fn pulls_down(error: f32, velocity: f32, target: f32, dt: f32) -> bool {
    spring_acceleration(error.max(-0.1 * target), velocity) <= -(velocity / dt)
}

/// walking and jump-arc/air-stop: the small-error velocity gain is 0.625 at 240 Hz.
/// Saturated air braking is 143 studs/s²; the floor limit varies with contact friction.
#[doc(hidden)]
pub fn drive_speed(current: Vec3, target: Vec3, acceleration: f32, dt: f32) -> Vec3 {
    let correction = (target - current) * (150.0 * dt).min(1.0);
    current + correction.clamp_length_max(acceleration * dt)
}

#[doc(hidden)]
pub const AIR_ACCELERATION: f32 = 143.0;

/// upright-response: both rigs corrected pitch and roll at 240 Hz. An 8-degree
/// pitch from rest gave -5.770809 rad/s on the floor and -4.663697 in freefall
/// after four ticks. In upright-diagonal, an isotropic rig spinning at 80 rad/s
/// about (X+Z)/sqrt(2) slowed to 13.28632 in four air ticks. The limit is on
/// angular acceleration magnitude. Truss trials measured the ground stiffness.
pub(crate) fn upright_speed(tilt: Vec3, spin: Vec3, supported: bool, dt: f32, decay: f32) -> Vec3 {
    let stiffness = if supported { 7000.0 } else { 5000.0 };
    let spin = Vec3::new(spin.x, 0.0, spin.z);
    let acceleration = (tilt * stiffness - spin * 100.0).clamp_length_max(4000.0);
    spin * decay + acceleration * dt
}

/// slopes-steps: at 15, 30, 40 and 45 degrees the uphill speed along the surface
/// was WalkSpeed, leaving WalkSpeed * cos(incline) horizontally. The limit includes equality.
#[doc(hidden)]
pub fn walk_velocity(walk: WalkInput, speed: f32, normal: Vec3, slope_cos: f32) -> Vec3 {
    let flat = walk.scaled().with_y(0.0);
    if normal.y <= 0.0 || flat == Vec3::ZERO { return Vec3::ZERO; }
    if normal == Vec3::Y { return walk.velocity(speed).with_y(0.0); }
    let rise = -flat.dot(normal);
    if normal.y < slope_cos - f32::EPSILON && rise > 0.0 {
        // Remove the uphill component while preserving lateral movement.
        let across = Vec3::Y.cross(normal).normalize_or_zero();
        return across * flat.dot(across) * speed;
    }
    Vec3::new(flat.x, rise / normal.y, flat.z).normalize_or_zero() * (speed * flat.length().min(1.0))
}

/// jump-arc and jump-gravity: the default power launches at 53, and height mode
/// follows sqrt(2gh). Gravity resumes on subsequent substeps.
#[doc(hidden)]
pub fn launch_speed(power_mode: bool, setting: f32, gravity: f32) -> f32 {
    if power_mode { setting.max(0.0) * 1.06 } else { (2.0 * gravity.max(0.0) * setting.max(0.0)).sqrt() }
}
