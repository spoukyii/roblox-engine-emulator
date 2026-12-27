use glam::{Mat3, Vec3};
use super::super::rows::{Row, Step};
use super::axes::{columns, At, Axes, Frame, Limit, Pair};
use super::{Kind, properties::Props};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::movers::alignment::in_kinds;
use in_kinds::{
    AlignType, Goal, RESPONSE_FLOOR, controller, position_axes, response_floor, rigid_position, rotation_error,
};

#[doc(hidden)]
pub struct Alignment {
    goal: Goal,
    #[doc(hidden)]
    pub two: bool,
    #[doc(hidden)]
    pub force_frame: Frame,
    limit: Limit,
    speed: f32,
    p: f32,
    d: f32,
    reaction: bool,
    pub(super) rigid: bool,
    #[doc(hidden)]
    pub twist_impulse: Option<f32>,
}

impl Alignment {
    pub fn read(kind: Kind, props: &Props<'_>) -> Self {
        let k = props.k;
        let old = kind == Kind::BodyPosition;
        let angular = kind == Kind::AlignOrientation;
        let goal = match kind {
            Kind::AlignOrientation => {
                let mode = match props.choice(k.align_type) {
                    "PrimaryAxisParallel" => AlignType::Parallel,
                    "PrimaryAxisPerpendicular" => AlignType::Perpendicular,
                    "PrimaryAxisLookAt" => AlignType::LookAt,
                    // Studio 0.747 alignment: writing legacy Parallel directly kept PrimaryAxisOnly false and followed the full pose.
                    _ if props.boolean(k.primary_only) => AlignType::Parallel,
                    _ => AlignType::All,
                };
                let frame = props.cframe();
                // The secondary setter can leave a non-orthogonal ZVector. Only X and Y are goals.
                let mut world = Mat3::from(frame.matrix3);
                world.z_axis = world.x_axis.cross(world.y_axis);
                Goal::Orientation { world, kind: mode, look_at: frame.translation.into() }
            }
            _ => Goal::Position { world: props.vector(k.position), centre: old || props.boolean(k.centre), parent: old },
        };
        let rigid = !old && props.boolean(k.rigidity);
        let limit = if rigid { Limit::Unlimited }
            else if old { Limit::PerAxis(props.vector(k.max_force)) }
            else if !angular && props.choice(k.limit_mode) == "PerAxis" { Limit::PerAxis(props.vector(k.axes_force)) }
            else { Limit::Magnitude(props.number(if angular { k.max_torque } else { k.max_force })) };
        let mut response = props.number(k.responsiveness);
        if !old && !angular && response_floor() {
            response = response.max(RESPONSE_FLOOR);
        }
        let (p, d) = if old { legacy_gains(props) } else { (response * response * 0.25, response) };
        let force_frame = if !old && !angular && matches!(limit, Limit::PerAxis(_)) { props.frame(k.force_relative) } else { Frame::World };
        let primary = matches!(goal, Goal::Orientation { kind: AlignType::Parallel, .. });
        Self { goal, two: !old && props.choice(k.mode) == "TwoAttachment", force_frame, limit, p, d, rigid,
            twist_impulse: primary.then_some(0.0),
            speed: if old || rigid { f32::INFINITY } else { props.number(if angular { k.max_spin } else { k.max_velocity }).max(0.0) },
            reaction: !old && props.boolean(if angular { k.reaction_torque } else { k.reaction_force }) }
    }

    pub fn retain_history(&mut self, previous: &Self) {
        if self.rigid != previous.rigid { return; }
        if let (Some(last), Some(impulse)) = (previous.twist_impulse, &mut self.twist_impulse) { *impulse = last; }
    }

    pub fn emit(&mut self, step: &Step<'_>, rows: &mut Vec<Row>, pair: Pair, dt: f32) {
        let mut a = pair.driven;
        let target = pair.reference.filter(|_| self.two);
        let (error, at, mut basis, dimensions, sign) = match self.goal {
            Goal::Position { world, centre, parent } => {
                // In 0.747 reaction-offsets the centred drive stayed level while the reference
                // spun about its offset Attachment1 (0.000006 rad/s² RMS over 22 steps).
                if centre && !parent { a.pose.pos = a.centre; }
                let goal = target.map_or(world, |b| b.pose.pos);
                (goal - a.pose.pos, if parent { At::Centre } else { At::Points }, self.force_frame.basis(pair), 3, -1.0)
            }
            Goal::Orientation { world, kind, look_at } => {
                let goal = target.map_or(world, |b| b.pose.rot);
                if kind == AlignType::All {
                    (rotation_error(a.pose.rot, goal, self.rigid), At::Angular, Mat3::IDENTITY, 3, 1.0)
                } else {
                    let x = a.pose.rot.x_axis.normalize_or_zero();
                    let aim = if kind == AlignType::LookAt { target.map_or(look_at, |b| b.pose.pos) - a.pose.pos } else { goal.x_axis };
                    let Some(y) = aim.try_normalize() else { return };
                    let axis = x.cross(y);
                    let angle = axis.length().atan2(x.dot(y));
                    let normal = axis.try_normalize().unwrap_or(a.pose.rot.y_axis);
                    if kind == AlignType::LookAt {
                        // Each axis perpendicular to the line of sight can move the attachment as well
                        // as turn the body. The angular position error is 2 tan(angle/2).
                        let [_, t, u] = position_axes(y);
                        let denominator = 1.0 + x.dot(y);
                        let error = if self.rigid || denominator <= 0.0 { normal * angle } else { axis * (2.0 / denominator) };
                        (error, At::LineOfSight(y / aim.length()), Mat3::from_cols(t, u, y), 2, 1.0)
                    } else if kind == AlignType::Perpendicular {
                        // The perpendicular arm of 0.747 alignment has C=0.841003 and K=0.391161 at R=10.
                        (normal * (angle - std::f32::consts::FRAC_PI_2), At::Angular, Mat3::from_cols(normal, Vec3::ZERO, Vec3::ZERO), 1, -1.0)
                    } else { (normal * angle, At::Angular, Mat3::from_cols(normal, y.cross(normal), y), 2, 1.0) }
                }
            }
        };
        let motion = Axes { pair: Pair { driven: a, reference: target }, at, reaction: self.reaction };
        if dimensions == 3 && !basis.is_finite() { basis = Mat3::IDENTITY; }
        let axes = columns(basis);
        if self.rigid {
            if !error.is_finite() { return; }
            if matches!(self.goal, Goal::Position { .. }) {
                rigid_position(rows, motion, error, dt);
                return;
            }
            // Studio 0.747 alignment: a rigid 30-degree goal advanced at 12.54808 rad/s
            // in the pose channel, while the reported angular velocity stayed zero.
            let correction = error.clamp_length_max(12.54808 * dt) / dt;
            for &axis in &axes[..dimensions] {
                let mut row = motion.row(axis, 0.0, [f32::NEG_INFINITY, f32::INFINITY]);
                row.position_target = Some(axis.dot(correction));
                rows.push(row);
            }
            return;
        }
        let relative = motion.relative_speed();
        // At R = 150 and 200, two physical steps per frame predicted the measured
        // position acceleration to 0.00034% and 0.00009% RMS in the held-out take.
        let ticks = ((dt * 240.0).round() as usize).max(1);
        let wanted = if matches!(at, At::Angular) && dimensions == 3 {
            // The spring acts along the selected turn axis. Brake both transverse components.
            let axis = error.normalize_or_zero();
            controller(error, axis * relative.dot(axis), self.p, self.d, sign, dt / ticks as f32, ticks)
        } else if matches!(at, At::LineOfSight(_)) {
            // Studio 0.747 control-edge-cases: one P,D update per physical step predicts
            // the 36 held-out Adaptive intervals to 0.000112 rad/s². Four Fixed steps
            // reproduce the other clock. Spin about the sightline remains free.
            // Both 0.749 look-at-goal and control-edge-cases pairs fit the single
            // update within 4.3e-7 rad/s at PH3–14.
            let transverse = relative - basis.z_axis * basis.z_axis.dot(relative);
            transverse + (self.p * error - self.d * transverse) * dt
        } else { controller(error, relative, self.p, self.d, sign, dt / ticks as f32, ticks) };
        if let (Goal::Position { .. }, Limit::Magnitude(force)) = (&self.goal, self.limit) {
            // Studio 0.747 alignment, pos.offset: at frame 40 the radial and transverse
            // forces each reached 16, giving 22.6274 together. The transverse target was
            // zero. The resumed off-axis arm fits three separate caps to 0.000014 studs/s².
            let radial = error.normalize_or_zero();
            let axes = if radial == Vec3::ZERO { axes } else { position_axes(radial) };
            let speed = radial.dot(wanted).clamp(-self.speed, self.speed);
            Limit::PerAxis(Vec3::splat(force)).drive(step, rows, motion, &axes, Vec3::X * speed, dt);
            return;
        }
        let command = if matches!(at, At::Angular) && dimensions == 2 {
            Vec3::X * basis.x_axis.dot(wanted).clamp(-self.speed, self.speed)
        } else {
            basis.transpose() * wanted.clamp_length_max(self.speed)
        };
        if let (Some(_), Limit::Magnitude(torque)) = (self.twist_impulse, self.limit) {
            // Studio 0.747 movers/primary-axis-twist: both tangents reached 16 together.
            // On signed cubes and a 2 × 4 × 6 body, axial friction used about 2% of the
            // preceding physical step’s resultant tangent impulse, opposing either twist sign.
            let first = rows.len();
            Limit::PerAxis(Vec3::splat(torque)).drive(step, rows, motion, &axes[..2], command, dt);
            if rows.len() == first + 2 { self.emit_twist(rows, motion, axes[2]); }
        } else {
            self.limit.drive(step, rows, motion, &axes[..dimensions], command, dt);
        }
    }

    fn emit_twist(&self, rows: &mut Vec<Row>, motion: Axes, axis: Vec3) {
        let Some(previous) = self.twist_impulse else { return };
        let friction = 0.02 * previous;
        if friction > 0.0 && friction.is_finite() {
            rows.push(motion.row(axis, 0.0, [-friction, friction]));
        }
    }
}

// Studio 0.747 movers/legacy-default-gains matched BodyPosition within 0.000049 studs/s RMS.
// In movers/legacy-angular-gains the same limits predicted BodyGyro spin at D = 500, 700
// and 1250 within 0.0000016 rad/s RMS over six coarse steps following the second goal change.
fn legacy_gains(props: &Props<'_>) -> (f32, f32) {
    let d = props.number(props.k.d);
    let scale = if d > 384.0 { 384.0 / d } else { 1.0 };
    (props.number(props.k.p) * scale * scale, d * scale)
}

#[doc(hidden)]
pub struct Gyro {
    goal: Mat3,
    max_acceleration: Vec3,
    p: f32,
    d: f32,
    #[doc(hidden)]
    pub first_start: bool,
}

impl Gyro {
    pub fn read(props: &Props<'_>) -> Self {
        let k = props.k;
        let (p, d) = legacy_gains(props);
        Self { goal: props.cframe().matrix3.into(), max_acceleration: props.vector(k.max_torque).max(Vec3::ZERO), p, d, first_start: true }
    }

    pub fn emit(&mut self, step: &Step<'_>, rows: &mut Vec<Row>, pair: Pair, dt: f32) {
        let a = pair.driven;
        let to_local = a.pose.rot.transpose();
        let goal = to_local * self.goal;
        // Studio 0.747 legacy-movers, after the off-axis kick: the body's target up vector
        // sets pitch and roll, and the target back vector sets yaw. The Fixed B elastic
        // cube fit to 0.00412 rad/s² RMS; a shortest-rotation signal gave 4.269.
        let error = Vec3::new(goal.y_axis.z, goal.z_axis.x, -goal.y_axis.x);
        // Both clock modes applied a 1/240-second P,D increment at each physical start.
        // On the 2 × 4 × 6 block the MaxTorque components 16, 8 and 4 capped angular
        // acceleration at those values. Doubling a capped cube's density preserved its spin.
        let delta = (self.p * error - self.d * (to_local * a.spin)) / 240.0;
        let limit = self.max_acceleration * dt;
        let increment = if std::mem::take(&mut self.first_start) {
            super::startup::initial_gyro_increment(delta, limit, dt, a.spin == Vec3::ZERO)
        } else {
            delta.clamp(-limit, limit)
        };
        let world_delta = a.pose.rot * increment;
        let impulse = step.angular_impulse(a.body, world_delta);
        Axes { pair, at: At::Angular, reaction: false }.apply(rows, impulse);
    }
}
