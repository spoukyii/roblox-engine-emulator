//! Legacy actuator responses measured on the synthetic R6 and R15 rigs in Studio 0.747.
use glam::Vec3;


/// standing-height: after the first moving sample, this spring fits the 1-, 2- and
/// 4-stud raises within 0.000006 stud per recorded interval (four 0.747 traces).
#[doc(hidden)]
pub fn support_speed(error: f32, relative: f32, dt: f32) -> f32 {
    relative + spring_acceleration(error, relative) * dt
}

#[doc(hidden)]
pub fn spring_acceleration(error: f32, relative: f32) -> f32 { 3000.0 * error - 110.0 * relative }

/// rig-comparison and both corner walks: AutoRotate holds the signed error for a
/// scheduler frame. On a level floor a 90-degree turn used 120 Hz and the
/// 122–180-degree turns used 240 Hz for at least 60 fine ticks in the high-turn sweeps.
#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Turning {
    frame: Option<u64>,
    error: f32,
    paired_speed: Option<f32>,
    #[doc(hidden)]
    pub fine_ticks: u8,
    fine: bool,
}

impl Turning {
    #[doc(hidden)]
    pub fn snapshot(self) -> [u32; 6] {
        let frame = self.frame.unwrap_or(u64::MAX);
        [frame as u32, (frame >> 32) as u32, self.error.to_bits(), self.paired_speed.map_or(u32::MAX, f32::to_bits),
            self.fine_ticks.into(), self.fine.into()]
    }

    fn select_rate(&mut self, frame: u64, angle: f32, paired: bool) {
        if self.frame != Some(frame) {
            self.frame = Some(frame);
            self.error = angle;
            if paired && !self.fine && Self::sharp(angle) {
                self.fine = true;
                self.fine_ticks = 60;
                self.paired_speed = None;
            }
        }
        // A second turn held the high rate without restarting its quarter-second
        // minimum. In a normal-clock reversal the 60th tick fell inside the frame.
        if self.fine_ticks == 0 && !Self::sharp(self.error) { self.fine = false; }
    }

    pub fn paired_on_floor(&mut self, frame: u64, angle: f32) -> bool {
        self.select_rate(frame, angle, true);
        !self.fine
    }

    /// The turning motor and planar acceleration use the same rate.
    #[doc(hidden)]
    pub fn walk_in_pairs(&mut self, frame: u64, forward: Vec3, heading: Vec3) -> bool {
        self.paired_on_floor(frame, heading_error(forward, heading))
    }

    /// Integrate an upright motor once per translation update. The frame
    /// holds the heading error, including on ticks with no pose advance.
    #[doc(hidden)]
    pub fn motor(&mut self, frame: u64, angle: f32, spin: f32, step: (usize, f32), inertia: (f32, f32)) -> f32 {
        let (width, dt) = step;
        self.select_rate(frame, angle, width != 1);
        self.fine_ticks = self.fine_ticks.saturating_sub(1);
        self.paired_speed = None;
        if width == 0 { return spin; }
        let (moment, inverse) = inertia;
        let dt = width as f32 * dt;
        let torque = moment * (100.0 * (8.0 * self.error - spin));
        let damped = spin * ((0.95_f32.powf(dt) * inverse) * moment);
        damped + (torque * dt) * inverse
    }

    pub fn speed(&mut self, frame: u64, angle: f32, spin: f32, dt: f32, paired: bool, decay: [f32; 2]) -> f32 {
        self.select_rate(frame, angle, paired);
        let paired = paired && !self.fine;
        self.fine_ticks = self.fine_ticks.saturating_sub(1);
        if let Some(held) = self.paired_speed.take() && paired { return held; }
        let h = if paired { 2.0 * dt } else { dt };
        let speed = decay[usize::from(paired)] * spin + (800.0 * self.error - 100.0 * spin) * h;
        self.paired_speed = paired.then_some(speed);
        speed
    }

    pub fn reset(&mut self) { *self = Self::default(); }

    pub fn has_heading(&self) -> bool { self.frame.is_some() }

    pub fn can_skip_straight(&self) -> bool {
        !self.fine && self.fine_ticks == 0 && self.error == 0.0 && self.paired_speed.is_none_or(|v| v.to_bits() == 0)
    }

    pub fn skip_straight(&mut self, ticks: usize) {
        // A straight, upright rider still consumes its 120 Hz pair. Preserve the
        // phase so a direction change on the next frame sees the same held speed.
        if ticks % 2 == 1 { self.paired_speed = self.paired_speed.is_none().then_some(0.0); }
    }

    fn sharp(angle: f32) -> bool {
        // Both signs were paired through 121.75 degrees and single at 122 degrees.
        angle.abs() >= 2.125
    }
}

/// The two headings round independently. Keep the sign of zero for
/// a reversal, and wrap only after comparing with the full half turn.
#[doc(hidden)]
pub fn heading_error(forward: Vec3, heading: Vec3) -> f32 {
    if heading == Vec3::ZERO { return 0.0; }
    let yaw = |v: Vec3| f64::from(-v.x).atan2(f64::from(-v.z)) as f32;
    let diff = f64::from(yaw(heading) - yaw(forward));
    use std::f64::consts::{PI, TAU};
    (if diff > PI { diff - TAU } else if diff < -PI { diff + TAU } else { diff }) as f32
}

/// Roundoff in the inertia of a symmetric welded assembly can leave
/// tiny off-axis products even while its principal axis is vertical.
#[doc(hidden)]
pub fn upright_axis(up: Vec3, spin: Vec3, inverse_up: Vec3) -> bool {
    (up - Vec3::Y).length_squared() <= 1e-12 && spin.with_y(0.0).length_squared() <= 1e-12
        && inverse_up.with_y(0.0).length_squared() <= 1e-12 * inverse_up.y * inverse_up.y
}

/// What the turning motor still takes of a frame's turn to the camera (humanoid.rs `face_camera`), which itself is whole at once: half
/// of it for the frame's ticks on a floor, none in the air or for a turn of up to 0.1 rad. After one tick from rest 5.75 degrees left
/// 0.1673 rad/s, 60 left 1.7453 and 179 left 5.2069, walking as standing, and 5.7 degrees nothing (parity/rui_rotation_type_4, _6).
#[doc(hidden)]
pub fn camera_turn(turn: f32, supported: bool) -> f32 {
    if supported && turn.abs() > 0.1 { 0.5 * turn } else { 0.0 }
}
