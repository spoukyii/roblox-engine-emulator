//! Point rows for contacts between free boxes and spheres. A corner
//! samples all three components at once, then updates the two bodies
//! before the next point samples their velocities. The position solve
//! uses the same ordering but a different inertia and friction response.

use glam::{Mat3, Vec3};
use super::{Bodies, Cache, Contacts, ExternalEquation, Manifold, Pair, Row, Shape, Velocities, BOUNCE_SPEED, SLOP, face};

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pair: Pair,
    slot: usize,
    stride: usize,
    dt: f32,
    warm: f32,
    first: u8,
    manifold: Manifold,
}

pub(super) fn sample(b: &Bodies, pair: Pair, slot: usize, manifold: &Manifold, cache: &mut Cache, stride: usize, dt: f32) -> Option<Sample> {
    let (a, c) = (&b.shapes[pair.0], &b.shapes[pair.1]);
    if !b.meta[a.body].driven_rate.coupled && !b.meta[c.body].driven_rate.coupled {
        // An isolated box can land on an edge or a single corner. Use the
        // same point rows as a multi-body impact once the support is clipped.
        let (body, deck, n) = if b.inv_mass[a.body] == 0.0 { (c, a, manifold.normal) } else { (a, c, -manifold.normal) };
        let m = &b.meta[body.body];
        let Shape::Box { half } = deck.shape else { return None };
        let Shape::Box { half: size } = body.shape else { return None };
        if b.inv_mass[body.body] == 0.0 || b.inv_mass[deck.body] != 0.0 || m.constrained || !m.single_pair
            || m.parts.len() != 1 || m.shapes.len() != 1
            || !matches!(m.flight_shape, super::super::FlightShape::Cube { .. } | super::super::FlightShape::Block { .. })
            || m.driven_rate.ceiling != Some(4) || deck.pose.rot.y_axis != Vec3::Y || half.y >= half.x.min(half.z)
            || b.velocity.spin[deck.body] != Vec3::ZERO { return None; }
        if cache.len > 0 && cache.face_dt == 0.0 { return None; }
        if cache.len == 0 && manifold.len >= 2 {
            let local = deck.pose.rot.transpose();
            let offset = local * (body.pose.pos - deck.pose.pos);
            let axes = local * body.pose.rot;
            let extents = axes.x_axis.abs() * size.x + axes.y_axis.abs() * size.y + axes.z_axis.abs() * size.z;
            let edge = offset.abs() + extents;
            if edge.x <= half.x && edge.z <= half.z {
                // A tilted box can still slide on an edge. On a fixed
                // surface the slide must dominate the normal impact as
                // well as the fastest corner. A belt drives the slide
                // independently of the fall.
                let relative = b.velocity.linear[body.body] - b.velocity.linear[deck.body];
                let rim = b.velocity.spin[body.body].length() * size.length();
                let impact = if b.velocity.linear[deck.body] == Vec3::ZERO { relative.y.abs() } else { 0.0 };
                if manifold.len == 4 || relative.with_y(0.0).length() > rim + impact { return None; }
            }
            if manifold.len == 4 {
                cache.face_first = face::level_corner(a, c, manifold.normal).unwrap_or_else(|| {
                    if n.y != 1.0 || axes.y_axis.y.abs() < axes.y_axis.abs().max_element() { return 0; }
                    // A tilted rectangle can cut both sides of a corner. Pick
                    // the first triangle on the clipped face in deck space.
                    let mut vertices = [Vec3::ZERO; 4];
                    let mut seen = 0;
                    for p in &manifold.points {
                        let v = body.pose.rot.transpose() * (p.pos - body.pose.pos);
                        let index = usize::from(v.x > 0.0) + 2 * usize::from(v.z > 0.0);
                        let clipped = local * (p.pos - deck.pose.pos);
                        vertices[index] = Vec3::new(clipped.x, -p.depth, clipped.z);
                        seen |= 1 << index;
                    }
                    if seen == 15 { face::first_corner(&vertices) } else { 0 }
                });
            }
        }
    }
    let warm = if cache.len != 0 && cache.face_dt > 0.0 { dt / cache.face_dt } else { 0.0 };
    cache.refresh(manifold, &a.pose, &c.pose, SLOP);
    cache.face_dt = dt;
    cache.face_bias = 0.0;
    cache.pose_relaxation = 0.0;
    Some(Sample { pair, slot, stride, dt, warm, first: cache.face_first, manifold: *manifold })
}

struct Channel {
    linear: [f32; 2],
    angular: [Mat3; 2],
    diagonal: Vec3,
    target: f32,
    impulse: Vec3,
}

impl Channel {
    fn new(b: &Bodies, point: &Point, target: f32, pose: bool) -> Self {
        let scale = point.ends.map(|id| if pose { b.meta[id].joint_pose_scale } else { 1.0 });
        let linear = [0, 1].map(|k| b.inv_mass[point.ends[k]] * scale[k]);
        let mut diagonal = Vec3::splat(linear[0] + linear[1]);
        let angular = [0, 1].map(|k| {
            let id = point.ends[k];
            let arm = point.arms[k];
            let basis = point.basis;
            let jac = Mat3::from_cols(arm.cross(basis.x_axis), arm.cross(basis.y_axis), arm.cross(basis.z_axis));
            let response = (b.inv_inertia[id] * jac) * (scale[k] * if pose { 0.05 } else { 1.0 });
            for axis in 0..3 { diagonal[axis] += jac.col(axis).dot(response.col(axis)); }
            response
        });
        Self { linear, angular, diagonal: diagonal.recip(), target, impulse: Vec3::ZERO }
    }

    fn sweep(&mut self, p: &Point, v: &mut Velocities, relaxation: f32, friction: f32) {
        let [i, j] = p.ends;
        let speed = v.linear[j] + v.spin[j].cross(p.arms[1]) - (v.linear[i] + v.spin[i].cross(p.arms[0]));
        let rhs = Vec3::X * self.target - p.basis.transpose() * speed;
        let mut next = (self.impulse + rhs * self.diagonal) * relaxation;
        next.x = next.x.max(0.0);
        let limit = next.x * friction;
        if p.sliding {
            next.y = next.y.clamp(-limit, 0.0);
            next.z = 0.0;
        } else {
            next.y = next.y.clamp(-limit, limit);
            next.z = next.z.clamp(-limit, limit);
        }
        self.apply(p, v, next);
    }

    fn apply(&mut self, p: &Point, v: &mut Velocities, next: Vec3) {
        let [i, j] = p.ends;
        let delta = next - self.impulse;
        self.impulse = next;
        let force = p.basis * delta;
        v.linear[i] -= force * self.linear[0];
        v.linear[j] += force * self.linear[1];
        v.spin[i] -= self.angular[0] * delta;
        v.spin[j] += self.angular[1] * delta;
    }
}

struct Point {
    ends: [usize; 2],
    arms: [Vec3; 2],
    basis: Mat3,
    sliding: bool,
}

pub(super) struct Contact {
    slot: usize,
    index: usize,
    sweeps: usize,
    warm: f32,
    friction: f32,
    point: Point,
    velocity: Channel,
    pose: Channel,
}

impl Sample {
    pub(super) fn append(self, b: &Bodies, rows: &mut Vec<Contact>) {
        let (a, c) = (&b.shapes[self.pair.0], &b.shapes[self.pair.1]);
        let ends = [a.body, c.body];
        let [i, j] = ends;
        let (friction, elasticity) = a.material.combine(c.material);
        let n = self.manifold.normal;
        let mut order = [0, 1, 2, 3];
        // A rectangular support visits opposite corners successively.
        if self.manifold.len == 4 && n.y.abs() == 1.0 && (b.inv_mass[i] == 0.0 || b.inv_mass[j] == 0.0) {
            let part = if b.inv_mass[i] == 0.0 { c } else { a };
            let mut indices = [usize::MAX; 4];
            for (index, p) in self.manifold.points.iter().enumerate() {
                let local = part.pose.rot.transpose() * (p.pos - part.pose.pos);
                indices[usize::from(local.x > 0.0) + 2 * usize::from(local.z > 0.0)] = index;
            }
            if !indices.contains(&usize::MAX) {
                order = face::diagonals(self.first, n.y < 0.0).map(|k| indices[k]);
            }
        } else if self.manifold.len == 4 {
            // Number a clipped face in its supporting part's plane. The smaller
            // triangle starts, followed by its opposite. Finish on the deepest
            // point, whose impulse will also be the last one seen by the rail.
            let reference = if b.meta[j].driven_rate.slider { c } else { a };
            let local = reference.pose.rot.transpose();
            let axis = (local * n).abs().max_position();
            let (u, v) = match axis { 0 => (1, 2), 1 => (0, 2), _ => (0, 1) };
            let center = self.manifold.points.iter().map(|p| p.pos).sum::<Vec3>() * 0.25;
            let mut vertices = [Vec3::ZERO; 4];
            let mut indices = [usize::MAX; 4];
            for (index, p) in self.manifold.points.iter().enumerate() {
                let offset = local * (p.pos - center);
                let k = usize::from(offset[u] > 0.0) + 2 * usize::from(offset[v] > 0.0);
                vertices[k] = Vec3::new(offset[u], -p.depth, offset[v]);
                indices[k] = index;
            }
            if !indices.contains(&usize::MAX) {
                let first = face::first_corner(&vertices) as usize;
                let deep = if vertices[first ^ 1].y < vertices[first ^ 2].y { first ^ 1 } else { first ^ 2 };
                order = [first, first ^ 3, deep ^ 3, deep].map(|k| indices[k]);
            }
        }
        for &index in &order[..self.manifold.len as usize] {
            let p = self.manifold.points[index];
            let arms = [0, 1].map(|k| {
                let shape = [a, c][k];
                match shape.shape {
                    Shape::Ball { r } if b.meta[ends[k]].driven_rate.interrupted_width == 0 =>
                        (if k == 0 { n } else { -n }) * (r - 0.5 * p.depth),
                    _ => p.pos - b.pos[ends[k]],
                }
            });
            let incident = b.incoming_at(j, arms[1]) - b.incoming_at(i, arms[0]);
            let approach = incident.dot(n);
            let slip = incident - n * approach;
            let speed = slip.length();
            let sliding = speed > 1.0;
            let tangent = if sliding { slip / speed } else { face::sticking_axis(n) };
            let basis = Mat3::from_cols(n, tangent, n.cross(tangent));
            let point = Point { ends, arms, basis, sliding };
            let rebound = if approach <= -BOUNCE_SPEED { -approach * elasticity } else { 0.0 };
            let slop = match (&a.shape, &c.shape) {
                (Shape::Ball { .. }, Shape::Box { .. }) if b.inv_mass[j] == 0.0 => face::sphere_slop(speed, b.before_contact_forces.spin[i], true),
                (Shape::Box { .. }, Shape::Ball { .. }) if b.inv_mass[i] == 0.0 => face::sphere_slop(speed, b.before_contact_forces.spin[j], true),
                _ => face::slip_slop(speed),
            };
            // A shallow point limits motion driven into the plane by another row.
            // Clamp the impulse, leaving this target signed.
            let recovery = (p.depth - slop) * (1.0 - 0.3_f32.powi(self.stride as i32)) / self.dt;
            let velocity = Channel::new(b, &point, rebound, false);
            let pose = Channel::new(b, &point, recovery, true);
            rows.push(Contact { slot: self.slot, index, sweeps: 14 + 6 * self.stride, warm: self.warm, friction, point, velocity, pose });
        }
    }
}

pub(super) fn solve(b: &mut Bodies, contacts: &mut Contacts, rows: &mut Vec<Contact>,
    equations: &mut Vec<(usize, ExternalEquation)>, rails: &mut Vec<(usize, ExternalEquation)>, output: &mut [Row]) {
    let Some(count) = rows.iter().map(|c| c.sweeps).max() else { return };
    // A guided body shares the load, table and rail reactions at every
    // sweep. The axial actuator precedes contact and the rail locks follow it.
    rails.extend(equations.extract_if(.., |(_, eq)| eq.row.bodies.iter().any(|&id| {
        let m = &b.meta[id];
        b.inv_mass[id] > 0.0 && m.contact && m.driven_rate.slider && m.driven_rate.coupled
    })));
    for (_, eq) in rails.iter_mut() {
        // The separated pose rows have their own compliance, independent
        // of the softer rotational response of the moving body.
        eq.row.compliance = 0.001;
        eq.use_joint_pose_mass();
        eq.apply(eq.row.impulse, &mut b.velocity);
    }
    for c in rows.iter_mut() {
        if c.warm == 0.0 { continue; }
        let saved = contacts.current[c.slot].1.points[c.index];
        let initial = (c.point.basis.transpose() * saved.tangent).with_x(saved.normal) * c.warm;
        c.velocity.apply(&c.point, &mut b.velocity, initial);
    }
    for pass in 0..count {
        for (_, eq) in rails.iter_mut() {
            if !eq.bilateral() && pass < 14 + 6 * (eq.dt * 240.0).round() as usize { eq.solve(&mut b.velocity); }
        }
        for c in rows.iter_mut() {
            if pass >= c.sweeps { continue; }
            c.velocity.sweep(&c.point, &mut b.velocity, 0.999, c.friction);
            c.pose.sweep(&c.point, &mut b.correction, 0.95, if c.point.sliding { 0.0 } else { c.friction });
        }
        for (_, eq) in rails.iter_mut() {
            if eq.bilateral() && pass < 14 + 6 * (eq.dt * 240.0).round() as usize {
                eq.solve(&mut b.velocity);
                eq.solve_position(&mut b.correction);
            }
        }
    }
    for (index, eq) in rails.drain(..) { output[index].impulse = eq.row.impulse; }
    for row in rows.drain(..) {
        let cached = &mut contacts.current[row.slot].1.points[row.index];
        cached.normal = row.velocity.impulse.x;
        cached.tangent = row.point.basis * row.velocity.impulse.with_x(0.0);
        cached.pose = row.point.basis * row.pose.impulse;
    }
}
