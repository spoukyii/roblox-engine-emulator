//! What the crate `kinds` has of `world::physics::movers::alignment`, which itself is in `engine`

use super::*;
use glam::Mat3;
use glam::Quat;
use glam::Vec3;

#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub enum AlignType { All, Parallel, Perpendicular, LookAt }

#[doc(hidden)]
pub enum Goal {
    Position { world: Vec3, centre: bool, parent: bool },
    Orientation { world: Mat3, kind: AlignType, look_at: Vec3 },
}

/// Studio 0.749 fuzz-reduce-c1/r1142-server: a soft AlignPosition at Responsiveness 4 drives its body as one at 5 does
/// (speed 0.40274 after frame 1; the radial controller gives 0.25875 at 4 and 0.40172 at 5, its best fit 5.006). Roblox
/// documents the property's range as 5 to 200; nothing above 200 has been measured, so only the floor applies.
#[doc(hidden)]
pub const RESPONSE_FLOOR: f32 = 5.0;

/// R_ENGINE_ALIGN_RESPONSE_FLOOR=0: a soft AlignPosition drives at its Responsiveness however low, as before.
#[doc(hidden)]
pub fn response_floor() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_ALIGN_RESPONSE_FLOOR, &ON, |value| value != Some("0"))
}

#[doc(hidden)]
pub fn position_axes(radial: Vec3) -> [Vec3; 3] {
    let a = radial.abs();
    let seed = if a.x <= a.y && a.x <= a.z { Vec3::X } else if a.y <= a.z { Vec3::Y } else { Vec3::Z };
    let tangent = radial.cross(seed).normalize();
    [radial, tangent, radial.cross(tangent)]
}

#[doc(hidden)]
pub fn rigid_position(rows: &mut Vec<Row>, mut motion: Axes, error: Vec3, dt: f32) {
    // Both Studio 0.747 rigid-position-size modes oppose motion at the common midpoint.
    // At a transverse 24-stud gap the block spun at 0.0041241 rad/s on frame one.
    // A settled rigid-goal-edit arm moved 1.19826245 studs toward a 3-stud goal
    // in one 1/60 s start. The limit is 72 studs/s before the block conditions it.
    let midpoint = motion.pair.driven.pose.pos + 0.5 * error;
    motion.pair.driven.pose.pos = midpoint;
    if let Some(b) = &mut motion.pair.reference { b.pose.pos = midpoint; }
    let correction = error.clamp_length_max(72.0 * dt);
    let target = correction / dt;
    let mut block = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| {
        let mut row = motion.row(axis, 0.0, [f32::NEG_INFINITY, f32::INFINITY]);
        row.position_target = Some(target.dot(axis));
        row
    });
    Row::use_midpoint_block(&mut block);
    rows.extend(block);
}

#[doc(hidden)]
pub fn rotation_error(orientation: Mat3, goal: Mat3, rigid: bool) -> Vec3 {
    // alignment, 0.747: the world shortest rotation for Rx(30°) Rz(20°) predicted the
    // held-out acceleration within 0.0000122 rad/s² RMS over 28 frames.
    let relative = (Quat::from_mat3(&goal) * Quat::from_mat3(&orientation).conjugate()).normalize();
    let error = (if relative.w < 0.0 { -relative } else { relative }).to_scaled_axis();
    if rigid { return error; }
    let angle = error.length();
    if angle <= 0.01_f32.to_radians() { return Vec3::ZERO; }
    // Studio 0.751: a 0.04° goal about Y starts spinning about +X, while 0.08° starts
    // about Y. Close to zero or a half turn, the first usable column of I + R sets the axis.
    if angle.sin().abs() <= 0.001 {
        let sum = Mat3::IDENTITY + goal * orientation.transpose();
        for axis in [sum.x_axis, sum.y_axis, sum.z_axis] {
            if axis.length_squared() > 1e-6 { return axis.normalize() * angle; }
        }
    }
    error
}

// Studio 0.747 alignment-gains: four 1/240 s virtual ticks predicted take B at R=5,10,20,40
// to 0.00058–0.00069% relative acceleration RMS. The cube advanced one frame at the final command.
// BodyPosition with P=64,D=16 gave 57.81055 e - 14.83508 v, independent of the cube's density.
// In the 0.749 movers-bounded probe this also predicted every subsequent coarse
// AlignPosition command within 9e-7 stud/s at R5 and R20 (both takes).
#[doc(hidden)]
pub fn controller(mut error: Vec3, mut velocity: Vec3, p: f32, d: f32, sign: f32, dt: f32, ticks: usize) -> Vec3 {
    for _ in 0..ticks {
        let acceleration = p * error - d * velocity;
        error += sign * dt * velocity;
        velocity += dt * acceleration;
    }
    velocity
}
