//! An isolated body on a fixed plane exchanges no impulse with other contacts.
//! A centred sphere has a scalar response. A box couples four corner impulses.

use glam::{DVec3, Mat3, Vec3};
use super::super::body::Collider;
use super::{Bodies, Cache, Manifold, Pair, Shape, BOUNCE_SPEED, SLOP};

#[derive(Clone, Copy)]
pub(super) struct Response {
    pub(super) level_support: bool,
    linear: Vec3,
    spin: Vec3,
    correction: Vec3,
    level: Vec3,
}

impl Response {
    pub(super) fn apply(self, bodies: &mut Bodies, id: usize) {
        bodies.velocity.linear[id] = self.linear;
        bodies.velocity.spin[id] = self.spin;
        bodies.correction.linear[id] += self.correction;
        bodies.correction.spin[id] += self.level;
    }
}

#[derive(Default)]
struct Corner {
    target: DVec3,
    basis: Mat3,
    jacobian: Mat3,
    response: Mat3,
    mass: Vec3,
    impulse: DVec3,
}

impl Corner {
    fn new(arm: Vec3, inverse_mass: f32, inertia: Mat3, impulse: Vec3, basis: Mat3, target: Vec3) -> Self {
        let jacobian = Mat3::from_cols(arm.cross(basis.x_axis), arm.cross(basis.y_axis), arm.cross(basis.z_axis));
        let response = inertia * jacobian;
        let diagonal = Vec3::splat(inverse_mass) + Vec3::new(
            jacobian.x_axis.dot(response.x_axis), jacobian.y_axis.dot(response.y_axis), jacobian.z_axis.dot(response.z_axis));
        let mass = diagonal.map(corner_mass);
        let target = target.as_dvec3() * mass.as_dvec3();
        let jacobian = jacobian * Mat3::from_diagonal(mass);
        Self { target, basis, jacobian, response, mass, impulse: impulse.as_dvec3() }
    }

    // The three components sample the same point velocity. Applying the
    // rounded normal impulse first preserves the small angular residual
    // on the 0.2-stud box in drop/block-flat-low.
    fn apply(&self, delta: Vec3, inverse_mass: f32, linear: &mut Vec3, spin: &mut Vec3) {
        for k in [1, 2, 0] {
            *linear += self.basis.col(k) * (delta[k] * inverse_mass);
            *spin += self.response.col(k) * delta[k];
        }
    }
}

// Estimate the reciprocal of each diagonal, then refine in f32. This
// approximation to the multi-axis preconditioner is measured on aligned
// boxes. Above sqrt(2) the reciprocal changes by less than one output
// unit per input bin.
fn corner_mass(diagonal: f32) -> f32 {
    let unit = f32::from_bits(diagonal.to_bits() & 0x7f80_0000);
    if unit == 0.0 { return diagonal.recip(); }
    let x = diagonal / unit;
    let bin = if x < std::f32::consts::SQRT_2 { (4096.0 * x).floor() } else { (4096.0 * x).round() };
    let estimate = ((4096.0 * 8192.0) / bin).round().min(8190.0) / 8192.0 / unit;
    estimate * (2.0 - diagonal * estimate)
}

// For a level landing, all four contact depths can be identical.
// Clip the incident rectangle against the four sides of the reference
// face in winding order. Cutting both endpoints of its leading edge
// advances the first vertex. Quarter-turns preserve a rectangle, so
// only that vertex is needed to recover the two diagonals.
pub(super) fn level_corner(a: &Collider, b: &Collider, normal: Vec3) -> Option<u8> {
    let (Shape::Box { half: ha }, Shape::Box { half: hb }) = (&a.shape, &b.shape) else { return None };
    let (ra, rb) = (a.pose.rot, b.pose.rot);
    if normal.y.abs() != 1.0 || ra.y_axis != Vec3::Y || rb.y_axis != Vec3::Y { return None; }
    let local = ra.transpose() * rb.x_axis;
    if local.abs().max_element() != 1.0 || local.x * local.z != 0.0 { return None; }
    let (u, v) = (ra.x_axis, normal.cross(ra.x_axis));
    let offset = b.pose.pos - a.pose.pos;
    let mut start = rb.x_axis + normal.cross(rb.x_axis);
    for (dir, limit) in [(u, ha.x), (v, ha.z), (-u, ha.x), (-v, ha.z)] {
        let next = start.cross(normal);
        if (start + next).dot(dir) > 1.0 && offset.dot(dir) + (rb.transpose() * dir).abs().dot(*hb) > limit {
            start = next;
        }
    }
    let axes = if normal.y > 0.0 { rb } else { ra };
    let first = axes.transpose() * normal.cross(start);
    Some(u8::from(first.x > 0.0) | (u8::from(first.z > 0.0) << 1))
}

pub(super) fn diagonals(first: u8, reversed: bool) -> [usize; 4] {
    let mut order = [[0, 3, 2, 1], [1, 2, 0, 3], [2, 1, 3, 0], [3, 0, 1, 2]][first as usize];
    if reversed { order.swap(2, 3); }
    order
}

// The deepest vertex fixes one diagonal. The other two vertices form
// triangles with it. Start at the vertex with the smaller projected area.
// Evaluate in the floor's frame: nearly level faces frequently tie in f32.
pub(super) fn first_corner(vertices: &[Vec3; 4]) -> u8 {
    let mut deep = 1;
    for i in [3, 2, 0] {
        if vertices[i].y < vertices[deep].y { deep = i; }
    }
    let p = vertices[deep];
    let diagonal = vertices[deep ^ 3] - p;
    let area = |i: usize| {
        let edge = vertices[i] - p;
        (edge.x * diagonal.z - edge.z * diagonal.x).abs()
    };
    let left = if deep == 0 || deep == 3 { 2 } else { 0 };
    (if area(left) > area(left ^ 3) { left ^ 3 } else { left }) as u8
}

// Sticking friction clamps two components independently. Use a
// consistent tangent frame on a face and between two rolling bodies.
pub(super) fn sticking_axis(n: Vec3) -> Vec3 {
    n.cross(Vec3::AXES[n.abs().min_position()]).normalize()
}

pub(super) fn slip_slop(slip: f32) -> f32 {
    SLOP - (SLOP - 0.0001) * (slip - 1.0).clamp(0.0, 20.0) / 19.0
}

pub(super) fn sphere_slop(slip: f32, spin: Vec3, rolling: bool) -> f32 {
    // The bank and lane recordings separate sliding from rolling.
    // After sticking, the depth bound uses the total spin, including
    // the component about the plane normal.
    if rolling && slip <= 1.0 && spin != Vec3::ZERO { SLOP.min(9.815 / spin.length_squared()) }
    else { slip_slop(slip) }
}

// One reciprocal refinement. Approximate the initial estimate in equally
// spaced mantissa bins so the result is independent of the host's SIMD
// instructions. The initial precision is inferred from rebound-grid and
// the material sweeps, where the last bit survives several bounces.
pub(super) fn normal_mass(inverse: f32) -> f32 {
    let unit = f32::from_bits(inverse.to_bits() & 0x7f80_0000);
    if unit == 0.0 { return inverse.recip(); }
    const BINS: f32 = 8192.0;
    let midpoint = (BINS * (inverse / unit)).floor() + 0.5;
    let estimate = ((BINS * BINS) / midpoint).ceil() / BINS / unit;
    estimate * (2.0 - inverse * estimate)
}

// Clip the two overhanging corners along their original edges. Keep
// the slab axis as well as the identities of the cut corners.
fn clip(vertices: &mut [Vec3; 4], slab: Vec3) -> Option<(u8, usize)> {
    let mut cuts = 0;
    let mut side = 0;
    for axis in [0, 2] {
        for sign in [-1.0, 1.0] {
            let gap = vertices.map(|p| p[axis] * sign - slab[axis]);
            let outside = std::array::from_fn::<_, 4, _>(|i| gap[i] > 0.0);
            if !outside.contains(&true) { continue; }
            if cuts != 0 { return None; }
            side = axis;
            cuts = (0..4).fold(0, |mask, k| mask | (u8::from(outside[k]) << k));
            let across = match cuts { 5 | 10 => 1, 3 | 12 => 2, _ => return None };
            for k in 0..4 {
                if !outside[k] { continue; }
                let other = k ^ across;
                vertices[k] = vertices[k].lerp(vertices[other], gap[k] / (gap[k] - gap[other]));
            }
        }
    }
    Some((cuts, side))
}

// Sweeping a tipped box across a slab in Studio 0.751 gives two
// different thresholds. At a new contact, the face wins until its
// penetration exceeds the competing edge by 2%. After the face is
// loaded, a .01995-stud shift keeps it and .02005 selects afresh.
// Keep the anchor from the last search, not from the preceding tick.
fn support_plane(cache: &mut Cache, slab: Vec3, half: Vec3, offset: Vec3, axes: Mat3, cuts: u8, side: usize) -> Option<Vec3> {
    let q = axes.y_axis;
    let deck = slab.y + half.dot((axes.transpose() * Vec3::Y).abs()) - offset.y;
    let underside = half.y + slab.dot(q.abs()) - offset.dot(q);
    if let Some(depth) = cache.face_depth {
        let now = if cache.underside { underside } else { deck };
        if (now - depth).abs() < 0.02 && (cuts != 0 || !cache.underside) {
            return Some(if cache.underside { q } else { Vec3::Y });
        }
    }
    cache.face_depth = None;
    cache.underside = false;
    if cuts != 0 {
        // The edge left by clipping runs along one axis of the slab.
        // The box edge that crossed it supplies the other direction.
        let across = if cuts == 5 || cuts == 10 { axes.x_axis } else { axes.z_axis };
        let n = Vec3::AXES[2 - side].cross(across).try_normalize()?;
        let edge = slab.dot(n.abs()) + half.dot((axes.transpose() * n).abs()) - offset.dot(n).abs();
        if deck.min(underside) > 1.02 * edge { return None; }
        cache.underside = underside < deck;
    }
    let depth = if cache.underside { underside } else { deck };
    if depth < 0.1 { cache.face_depth = Some(depth); }
    Some(if cache.underside { q } else { Vec3::Y })
}

// Intersect the slab's upper edge with the side planes of the box.
// The second witness is the projection onto the tilted underside.
fn edge_witness(local: Vec3, side: usize, slab: Vec3, offset: Vec3, axis: Vec3, extent: f32) -> Option<Vec3> {
    let along = 2 - side;
    if axis[along].abs() <= f32::EPSILON { return None; }
    let mut p = local.with_y(slab.y);
    p[along] = 0.0;
    p[along] = (extent - axis.dot(p - offset)) / axis[along];
    (p[along].abs() <= slab[along]).then_some(p)
}

fn tangent_basis(up: Vec3) -> Mat3 {
    if up == Vec3::Y { return Mat3::IDENTITY; }
    let z = Vec3::X.cross(up).normalize();
    Mat3::from_cols(up.cross(z), up, z)
}

pub(super) fn solve(bodies: &Bodies, pair: Pair, poses: [&super::super::collide::Pose; 2], manifold: &Manifold, cache: &mut Cache, stride: usize, dt: f32) -> Option<Response> {
    let (a, b) = (&bodies.shapes[pair.0], &bodies.shapes[pair.1]);
    let (body, floor, sign) = if bodies.inv_mass[a.body] == 0.0 { (b, a, 1.0) } else { (a, b, -1.0) };
    let (id, fixed) = (body.body, floor.body);
    let plane = poses[usize::from(fixed == b.body)];
    let meta = &bodies.meta[id];
    if !meta.single_pair && (meta.driven_rate.coupled || meta.driven_rate.contacts != 1)
        || meta.constrained || meta.parts.len() != 1 || bodies.inv_mass[id] == 0.0
        || meta.board.is_some_and(|b| b.throttle != 0.0 || b.steering())
        || bodies.inv_mass[fixed] != 0.0 || bodies.velocity.spin[fixed] != Vec3::ZERO { return None; }

    let surface = bodies.velocity.linear[fixed];
    if surface.y != 0.0 || surface != Vec3::ZERO && !matches!(body.shape, Shape::Box { .. }) { return None; }
    let normal = sign * manifold.normal;
    if let Shape::Ball { r } = body.shape && meta.driven_rate.ceiling == Some(4)
        && let super::super::FlightShape::Ball { moment, .. } = meta.flight_shape && manifold.len == 1
        && body.pose.pos == bodies.pos[id] {
        // bounce/one-stud-boundary: use the incident speed before the
        // gravity kick, including the endpoint at exactly one stud/s.
        let incident = bodies.before_contact_forces.linear[id];
        let u = incident.dot(normal);
        let free = bodies.velocity.linear[id].dot(normal);
        let (friction, elasticity) = a.material.combine(b.material);
        // The box-space closest point is normalized by multiplying by
        // the reciprocal distance. Even on an axis the resulting Jacobian
        // can be one ulp short of 1. Keep the geometric normal for slip.
        let gap = match floor.shape {
            Shape::Box { half } => super::super::collide::sphere::box_distance(body.pose.pos, &floor.pose, half),
            Shape::Ball { .. } => 0.0,
            _ => return None,
        };
        let n = if gap == 0.0 { 1.0 } else { gap * gap.recip() };
        let projected = u * n;
        let rebound = if projected <= -BOUNCE_SPEED { -projected * elasticity } else { 0.0 };
        let ratio = if cache.len == 1 && cache.face_dt > 0.0 { dt / cache.face_dt } else { 0.0 };
        cache.face_bias *= ratio;
        cache.refresh(manifold, &a.pose, &b.pose, SLOP);
        cache.face_dt = dt;
        let target = rebound + cache.face_bias;
        let inverse = bodies.inv_mass[id] * n;
        let effective = normal_mass(inverse * n);
        let jacobian = effective * n;
        let rhs = f64::from(effective) * f64::from(target - free * n);
        let (mut impulse, mut response) = (0.0_f64, 0.0_f32);
        // Keep the accumulator in double precision but round each body
        // response. Four sweeps settle the single normal equation.
        for _ in 0..4 {
            let next = ((rhs - f64::from(jacobian * response) + impulse) * f64::from(0.999_f32)).max(0.0);
            response += inverse * (next - impulse) as f32;
            impulse = next;
        }
        let speed = free + response;
        let speed = if speed.is_subnormal() { 0.0 } else { speed };
        cache.points[0].normal = impulse as f32;
        if speed.abs() < 0.01 && u != free { cache.face_bias -= 0.00009 * speed; }
        let depth = if meta.activity.vertical().is_some() && matches!(floor.shape, Shape::Box { .. }) {
            r - gap
        } else { manifold.points[0].depth };
        let mut linear = bodies.velocity.linear[id] - free * normal;
        let mut spin = bodies.before_contact_forces.spin[id];
        let mut slop = SLOP;
        if spin != Vec3::ZERO || linear != Vec3::ZERO {
            // The tangential impulse acts halfway between the two surface
            // witnesses. Using the radius alone leaves a rolling sphere too
            // fast as it settles into the support (rolling/slip-to-roll).
            let cofactor = moment * moment;
            let inverse = cofactor * (cofactor * moment).recip();
            let arm = -normal * (r - 0.5 * depth);
            let incoming = incident - normal * u + spin.cross(arm);
            let speed = incoming.length();
            slop = sphere_slop(speed, spin, matches!(floor.shape, Shape::Box { .. }));
            spin *= (0.95_f32.powf(dt) * inverse) * moment;
            let slip = linear + spin.cross(arm);
            let slip = if speed > 1.0 {
                let axis = incoming / speed;
                axis * axis.dot(slip).max(0.0)
            } else { slip };
            let turn = 2.5 / (r * r);
            let change = (-0.999 * slip / (1.0 + turn * arm.length_squared())).clamp_length_max(friction * response);
            linear += change;
            spin += arm.cross(change) * turn;
            cache.points[0].tangent = sign * change * meta.mass;
        }
        linear += normal * speed;
        // The overlap and foil drops show a small, decaying change to
        // compliance after a positive correction. A cold impact uses
        // 1/19 compliance, so its first correction has gain 0.95.
        let penetration = (depth - slop).max(0.0);
        let previous = if ratio == 0.0 { 0.0 } else { cache.pose_relaxation };
        let compliance = (1.0 - f64::from(previous)) / 19.0;
        let recovery = (1.0 / (1.0 + compliance)) as f32 * (1.0 - 0.3_f32.powi(stride as i32));
        cache.pose_relaxation = if penetration == 0.0 { 0.0 } else if previous == 0.0 { 0.00009 } else { 0.8 * previous };
        let correction = normal * (penetration * recovery / dt);
        let level_support = normal == Vec3::Y && meta.activity.vertical().is_none();
        return Some(Response { level_support, linear, spin, correction, level: Vec3::ZERO });
    }

    let Shape::Box { half: slab } = floor.shape else { return None };
    let Shape::Box { half } = &body.shape else { return None };
    if plane.rot.y_axis != Vec3::Y || normal.y <= 0.0 || body.pose.rot.y_axis.y <= 0.0 { return None; }
    let (friction, elasticity) = a.material.combine(b.material);
    let incoming = bodies.before_contact_forces.linear[id] - surface;
    let slide = incoming.x.hypot(incoming.z);
    let fresh = cache.len == 0;
    let roundoff = 16.0 * f32::EPSILON * body.pose.pos.abs().max(*half).max_element().max(1.0);
    if !fresh && (!matches!(cache.len, 2 | 4) || cache.face_dt == 0.0
        || !cache.underside && cache.normal != sign * Vec3::Y) { return None; }

    let to_floor = plane.rot.transpose();
    let offset = to_floor * (body.pose.pos - plane.pos);
    let axes = to_floor * body.pose.rot;
    let mut vertices: [Vec3; 4] = std::array::from_fn(|i| {
        let x = if i & 1 == 0 { -half.x } else { half.x };
        let z = if i & 2 == 0 { -half.z } else { half.z };
        offset + axes * Vec3::new(x, -half.y, z)
    });
    let (cuts, side) = clip(&mut vertices, slab)?;
    if cuts != 0 && fresh && axes.y_axis == Vec3::Y { return None; }
    let local_up = support_plane(cache, slab, *half, offset, axes, cuts, side)?;
    let up = plane.rot * local_up;
    let mut support = *manifold;
    let mut order = [usize::MAX; 4];
    if cuts == 0 {
        if manifold.len != 4 || normal != Vec3::Y || bodies.before_contact_forces.spin[id].length() * half.length() > 1.0 { return None; }
        for (i, p) in manifold.points.iter().enumerate() {
            let vertex = body.pose.rot.transpose() * ((p.pos - body.pose.pos) - Vec3::Y * (0.5 * p.depth));
            if (vertex.x.abs() - half.x).abs() > roundoff || (vertex.z.abs() - half.z).abs() > roundoff
                || (vertex.y + half.y).abs() > roundoff { return None; }
            let corner = usize::from(vertex.x > 0.0) + 2 * usize::from(vertex.z > 0.0);
            if order[corner] != usize::MAX { return None; }
            order[corner] = i;
        }
    } else {
        // As a parcel pitches off a belt, the trailing corners can clear
        // the slab while both intersections still carry the load.
        // Preserve the two original corner features. The two intersections
        // start cold, then retain their own impulses as the edge travels.
        support.len = 0;
        support.normal = sign * up;
        for (k, v) in vertices.iter().enumerate() {
            let cut = cuts & (1 << k) != 0;
            let mut point = v.with_y(slab.y);
            let depth = if !cache.underside {
                slab.y - v.y
            } else if cut {
                let (axis, extent) = if cuts == 5 || cuts == 10 {
                    (axes.z_axis, if k & 2 == 0 { -half.z } else { half.z })
                } else {
                    (axes.x_axis, if k & 1 == 0 { -half.x } else { half.x })
                };
                point = edge_witness(*v, side, slab, offset, axis, extent)?;
                half.y + local_up.dot(point - offset)
            } else {
                let depth = (slab.y - v.y) / local_up.y;
                point = *v + local_up * depth;
                depth
            };
            if depth < 0.0 {
                if cut { return None; }
                continue;
            }
            order[k] = support.len as usize;
            support.len += 1;
            let p = &mut support.points[order[k]];
            p.depth = depth;
            p.pos = plane.pos + plane.rot * (point - local_up * (0.5 * depth));
        }
        if support.len == 3 { return None; }
    }
    for k in 0..4 {
        if order[k] == usize::MAX { continue; }
        support.points[order[k]].id = k as u32 | (u32::from(cuts & (1 << k)) << 2);
    }
    let manifold = &support;

    let ratio = if fresh { 0.0 } else { dt / cache.face_dt };
    cache.face_bias *= ratio;
    cache.refresh(manifold, poses[0], poses[1], SLOP);
    let mass = bodies.inv_mass[id];
    let inertia = match meta.flight_shape {
        super::super::FlightShape::Cube { moment, .. } => Bodies::inverse_inertia(mass, Mat3::from_diagonal(Vec3::splat(moment))),
        super::super::FlightShape::Block { moments, .. } => {
            let inverse = Bodies::inverse_inertia(mass, Mat3::from_diagonal(moments));
            body.pose.rot * inverse * body.pose.rot.transpose()
        }
        _ => bodies.inv_inertia[id],
    };
    let arms: [Vec3; 4] = std::array::from_fn(|k| {
        if cache.underside && order[k] != usize::MAX {
            return support.points[order[k]].pos - bodies.pos[id];
        }
        let v = vertices[k];
        let midpoint = v + Vec3::Y * (0.5 * (slab.y - v.y));
        plane.pos + plane.rot * midpoint - bodies.pos[id]
    });
    if fresh {
        cache.face_first = level_corner(a, b, manifold.normal).unwrap_or_else(|| first_corner(&vertices));
    }
    let mut winding = diagonals(cache.face_first, sign < 0.0);
    if cuts != 0 {
        let along = if cuts == 5 || cuts == 10 { 2 } else { 1 };
        for k in &mut winding {
            if cuts & (1 << *k) != 0 { *k ^= along; }
        }
        if support.len == 2 {
            winding.sort_by_key(|&k| order[k] == usize::MAX);
        }
    }
    let indices = winding.map(|k| order[k]);
    let free_linear = bodies.velocity.linear[id];
    let free_spin = bodies.velocity.spin[id];
    let mut depths = [0.0; 4];
    let mut bouncing = false;
    let mut corners = winding.map(|k| {
        let i = order[k];
        if i == usize::MAX { return Corner::default(); }
        let saved = cache.points[i];
        let warm = (Vec3::Y * saved.normal + sign * saved.tangent) * ratio;
        let arm = arms[k];
        // Restitution and sliding use the incident velocity of this corner,
        // before gravity and angular damping. Keep the basis fixed in the solve.
        let v = incoming + bodies.before_contact_forces.spin[id].cross(arm);
        let approach = up.dot(v);
        let slip = v - up * approach;
        let bounce = if approach <= -BOUNCE_SPEED { -elasticity * approach } else { 0.0 };
        bouncing |= bounce != 0.0;
        // A pitching box can brake at one corner while another slides.
        let slop = slip_slop(if up == Vec3::Y { v.x.hypot(v.z) } else { slip.length() });
        depths[i] = if cache.underside { support.points[i].depth } else { slab.y - vertices[k].y } - slop;
        let basis = if slide > 1.0 {
            let z = slip.normalize_or(tangent_basis(up).z_axis);
            Mat3::from_cols(z.cross(up), up, z)
        } else { tangent_basis(up) };
        let target = Vec3::Y * (cache.face_bias + bounce) - basis.transpose() * (free_linear - surface + free_spin.cross(arm));
        Corner::new(arm, mass, inertia, warm, basis, target)
    });
    let corners = &mut corners[..support.len as usize];
    let (linear, spin) = sweep(corners, mass, friction, slide > 1.0, stride, 0.999);
    for (c, i) in corners.iter().zip(indices) {
        cache.points[i].normal = c.impulse.y as f32;
        cache.points[i].tangent = sign * c.impulse.as_vec3().with_y(0.0);
    }
    cache.face_dt = dt;
    let linear = free_linear + linear;
    let spin = free_spin + spin;
    if !bouncing && (!fresh || stride > 1) { cache.face_bias -= 0.0001 * linear.dot(up); }

    // Solve penetration in all three axes. Even a vertical landing moves
    // the corners sideways as the box levels, and friction opposes that
    // motion. Cached pose impulses already have units of velocity.
    let (correction, level) = if depths.iter().zip(&manifold.points).any(|(&depth, p)| depth > 0.0 && p.depth > 0.0) {
        let rate = (1.0 - 0.3_f32.powi(stride as i32)) / dt;
        for ((c, i), k) in corners.iter_mut().zip(indices).zip(winding) {
            let target = Vec3::Y * (depths[i] * rate);
            *c = Corner::new(arms[k], mass, inertia * 0.05, cache.points[i].pose, tangent_basis(up), target);
        }
        let result = sweep(corners, mass, if slide <= 1.0 { friction } else { 0.0 }, false, stride, 0.95);
        for (c, i) in corners.iter().zip(indices) { cache.points[i].pose = c.impulse.as_vec3(); }
        result
    } else {
        for p in &mut cache.points { p.pose = Vec3::ZERO; }
        (Vec3::ZERO, Vec3::ZERO)
    };
    Some(Response { level_support: up == Vec3::Y, linear, spin, correction, level })
}

// The velocity and pose solves use the same contact ordering and cone.
// Velocity responds with full inertia, pose with reduced angular response.
fn sweep(corners: &mut [Corner], mass: f32, friction: f32, sliding: bool, stride: usize, relaxation: f32) -> (Vec3, Vec3) {
    // Accumulate the contact response separately. Adding the free velocity
    // at every sweep changes the small residual published at rest.
    let (mut linear, mut spin) = (Vec3::ZERO, Vec3::ZERO);
    for c in corners.iter() {
        c.apply(c.impulse.as_vec3(), mass, &mut linear, &mut spin);
    }
    // Studio 0.751 friction/weights-body-zero: the first fine contact leaves
    // 0.000392833 rad/s of spin. Evaluate all axes at the same point velocity,
    // then apply the corner's impulse before visiting the opposite corner.
    for _ in 0..14 + 6 * stride {
        for c in corners.iter_mut() {
            let speed = c.mass * (c.basis.transpose() * linear) + c.jacobian.transpose() * spin;
            let mut next = (c.target - speed.as_dvec3() + c.impulse) * f64::from(relaxation);
            next.y = next.y.max(0.0);
            let bound = f64::from(friction) * next.y;
            if !sliding {
                next.x = next.x.clamp(-bound, bound);
                next.z = next.z.clamp(-bound, bound);
            } else {
                next.x = 0.0;
                next.z = next.z.clamp(-bound, 0.0);
            }
            let delta = next - c.impulse;
            c.impulse = next;
            c.apply(delta.as_vec3(), mass, &mut linear, &mut spin);
        }
    }
    (linear, spin)
}
