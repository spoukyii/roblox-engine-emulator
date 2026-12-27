//! Simultaneous point contacts of free spheres. Unlike the single
//! support in face.rs, each impulse changes the velocity seen at the
//! next contact. Keep narrowphase workers independent and visit their
//! results in broadphase order on both the serial and parallel paths.

use super::{Bodies, Cache, Contacts, Manifold, Pair, Shape, BOUNCE_SPEED, SLOP, face};
use glam::Vec3;

#[derive(Clone, Copy)]
pub(super) struct Sample {
    slot: usize,
    stride: usize,
    dt: f32,
    normal: Vec3,
    depth: f32,
    radii: [f32; 2],
    friction: f32,
    elasticity: f32,
    plane: bool,
}

pub(super) fn sample(b: &Bodies, pair: Pair, slot: usize, manifold: &Manifold, cache: &mut Cache, stride: usize, dt: f32) -> Option<Sample> {
    if manifold.len != 1 { return None; }
    let (a, c) = (&b.shapes[pair.0], &b.shapes[pair.1]);
    let radius = |index: usize| {
        let shape = &b.shapes[index];
        let id = shape.body;
        if b.inv_mass[id] == 0.0 {
            return (matches!(shape.shape, Shape::Box { .. } | Shape::Ball { .. })
                && b.velocity.linear[id] == Vec3::ZERO && b.velocity.spin[id] == Vec3::ZERO).then_some(0.0);
        }
        let m = &b.meta[id];
        let Shape::Ball { r } = shape.shape else { return None };
        (m.driven_rate.ceiling == Some(4) && !m.constrained && m.parts.len() == 1
            && m.shapes.len() == 1 && shape.pose.pos == b.pos[id] && r > 0.0).then_some(r)
    };
    let radii = [radius(pair.0)?, radius(pair.1)?];
    if radii == [0.0; 2] { return None; }
    let (friction, elasticity) = a.material.combine(c.material);
    let depth = manifold.points[0].depth;
    cache.refresh(manifold, &a.pose, &c.pose, SLOP);
    cache.face_dt = dt;
    cache.face_bias = 0.0;
    cache.pose_relaxation = 0.0;
    let plane = matches!(a.shape, Shape::Box { .. }) || matches!(c.shape, Shape::Box { .. });
    let normal = if plane {
        manifold.normal
    } else {
        let delta = c.pose.pos - a.pose.pos;
        delta.try_normalize().unwrap_or(manifold.normal)
    };
    Some(Sample { slot, stride, dt, plane, normal, depth, radii, friction, elasticity })
}

pub(super) struct Contact {
    sample: Sample,
    ends: [usize; 2],
    arms: [f32; 2],
    torque: [f32; 2],
    pose: [f32; 2],
    jacobian: Vec3,
    target: f64,
    incoming: Vec3,
    free: [Vec3; 2],
    tangent_mass: f32,
    tangent_axis: Vec3,
    sliding: bool,
    recovery: f32,
    impulse: f64,
    tangent: Vec3,
    correction: f32,
}

impl Contact {
    pub(super) fn new(b: &Bodies, ends: [usize; 2], sample: Sample) -> Self {
        let [i, j] = ends;
        let n = sample.normal;
        // Midpoint of the two witnesses. In the peg and funnel
        // captures, using the surface radii overestimates spin.
        let arms = sample.radii.map(|r| if r == 0.0 { 0.0 } else { r - 0.5 * sample.depth });
        let torque = [0, 1].map(|k| {
            let radius = sample.radii[k];
            if radius > 0.0 { b.inv_mass[ends[k]] * 2.5 * arms[k] / (radius * radius) } else { 0.0 }
        });
        let incident = b.incoming_at(j, -n * arms[1]) - b.incoming_at(i, n * arms[0]);
        let approach = incident.dot(n);
        let slip = incident - n * approach;
        let speed = slip.length();
        let sliding = speed > 1.0;
        let tangent_axis = if sliding { slip / speed } else { face::sticking_axis(n) };
        let approach = if approach <= -BOUNCE_SPEED { -approach * sample.elasticity } else { 0.0 };
        let inverse = b.inv_mass[i] + b.inv_mass[j];
        let diagonal = (n * b.inv_mass[i]).dot(n) + (n * b.inv_mass[j]).dot(n);
        let normal_mass = face::normal_mass(diagonal);
        let incoming = b.velocity.linear[j] - b.velocity.linear[i];
        let jacobian = n * normal_mass;
        let target = f64::from(normal_mass) * f64::from(approach - n.dot(incoming));
        let tangent_mass = (inverse + arms[0] * torque[0] + arms[1] * torque[1]).recip();
        // Unlike the velocity solve, pose recovery splits by m^-0.3.
        let pose = ends.map(|id| b.inv_mass[id] * b.meta[id].joint_pose_scale);
        let slop = if let Some(fixed) = sample.radii.iter().position(|&r| r == 0.0) {
            let id = ends[1 - fixed];
            face::sphere_slop(speed, b.before_contact_forces.spin[id], sample.plane)
        } else {
            // Each rolling surface limits penetration. The faster spin
            // gives the tighter of the two bounds.
            let [a, c] = ends.map(|id| b.before_contact_forces.spin[id]);
            face::sphere_slop(speed, if a.length_squared() >= c.length_squared() { a } else { c }, true)
        };
        let recovery = (sample.depth - slop).max(0.0)
            * (1.0 - 0.3_f32.powi(sample.stride as i32)) / sample.dt;
        Self { sample, ends, arms, torque, pose, jacobian, target, incoming, free: [Vec3::ZERO; 2], tangent_mass, tangent_axis, sliding, recovery,
            impulse: 0.0, tangent: Vec3::ZERO, correction: 0.0 }
    }

    fn sweep(&mut self, b: &mut Bodies) {
        let [i, j] = self.ends;
        let n = self.sample.normal;
        let v = &mut b.velocity;
        let relative = self.incoming + (v.linear[j] - v.linear[i]);
        let speed = n.dot(relative);
        let slip = relative - n * speed - (v.spin[i] * self.arms[0] + v.spin[j] * self.arms[1]).cross(n);
        let response = self.jacobian.dot(v.linear[j]) - self.jacobian.dot(v.linear[i]);
        let impulse = (f64::from(0.999_f32) * (self.impulse + (self.target - f64::from(response)))).max(0.0);
        let limit = self.sample.friction * impulse as f32;
        let trial = (self.tangent - slip * self.tangent_mass) * 0.999;
        // The impact and the subsequent sweeps keep the incident sliding
        // direction. A sticking support can react along both tangents.
        let axis = self.tangent_axis;
        let tangent = if self.sliding {
            axis * trial.dot(axis).clamp(-limit, 0.0)
        } else {
            let other = n.cross(axis);
            axis * trial.dot(axis).clamp(-limit, limit) + other * trial.dot(other).clamp(-limit, limit)
        };
        let pose_speed = n.dot(b.correction.linear[j] - b.correction.linear[i]);
        let correction = (0.95 * (self.correction + (self.recovery - pose_speed) / (self.pose[0] + self.pose[1]))).max(0.0);
        let delta = (impulse - self.impulse) as f32;
        let side = tangent - self.tangent;
        let torque = (tangent - self.tangent).cross(n);
        let lift = n * (correction - self.correction);
        v.linear[i] -= (n * b.inv_mass[i]) * delta + side * b.inv_mass[i];
        v.linear[j] += (n * b.inv_mass[j]) * delta + side * b.inv_mass[j];
        v.spin[i] += torque * self.torque[0];
        v.spin[j] += torque * self.torque[1];
        b.correction.linear[i] -= lift * self.pose[0];
        b.correction.linear[j] += lift * self.pose[1];
        self.impulse = impulse;
        self.tangent = tangent;
        self.correction = correction;
    }
}

pub(super) fn solve(b: &mut Bodies, contacts: &mut Contacts, rows: &mut Vec<Contact>) {
    let Some(width) = rows.iter().map(|r| r.sample.stride).max() else { return };
    // Accumulate the response separately from the free motion. Rounding
    // the incident velocity again on every sweep changes the rebound
    // of equal rubber balls by several units in the last place. The
    // first row using a body saves its velocity, later rows save zero.
    for row in rows.iter_mut() {
        row.free = row.ends.map(|i| std::mem::take(&mut b.velocity.linear[i]));
    }
    for pass in 0..14 + 6 * width {
        for row in rows.iter_mut() {
            if pass < 14 + 6 * row.sample.stride { row.sweep(b); }
        }
    }
    for row in rows.drain(..) {
        for (i, velocity) in row.ends.into_iter().zip(row.free) { b.velocity.linear[i] += velocity; }
        let point = &mut contacts.current[row.sample.slot].1.points[0];
        point.normal = row.impulse as f32;
        point.tangent = row.tangent;
    }
}
