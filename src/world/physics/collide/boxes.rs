use super::contacts::feature_id;
use super::{ContactPoint, Manifold, Pose, Shape};
use glam::{Mat3, Vec2, Vec3, Vec3A, Vec3Swizzles};

#[derive(Clone, Copy)]
enum Axis {
    A(usize),
    B(usize),
    Edge(usize, usize),
}

fn mask(axis: usize, sign: f32) -> u32 {
    1 << (axis + if sign < 0.0 { 3 } else { 0 })
}
fn feature(v: Vec3, omit: usize) -> u32 {
    (0..3).filter(|&i| i != omit).fold(0, |bits, i| bits | mask(i, v[i]))
}

// Studio 0.747, box-ties: centered face ties prefer local Z, then Y, then X.
fn minimum_face(depths: Vec3, centers: Vec3, half: Vec3) -> usize {
    let first = depths.min_position();
    if centers[first] == 0.0 {
        // Composing a common world rotation can round equal support radii one ULP apart.
        let roundoff = 2.0 * f32::EPSILON * depths[first].abs();
        for i in (first + 1..3).rev() {
            if centers[i] == 0.0 && (depths[i] == depths[first] || half[i] == half[first] && depths[i] - depths[first] <= roundoff) {
                return i;
            }
        }
    }
    first
}

// Classify a witness by both physical box features even when their edges are flush within f32 resolution.
fn face_feature(half: Vec3, face: usize, sign: f32, vertex: Vec3) -> u32 {
    let mut bits = mask(face, sign);
    for k in [(face + 1) % 3, (face + 2) % 3] {
        if (vertex[k].abs() - half[k]).abs() <= 16.0 * f32::EPSILON * half[k] {
            bits |= mask(k, vertex[k]);
        }
    }
    bits
}

fn oriented(a: Vec3, pa: &Pose, b: Vec3, pb: &Pose, margin: f32, out: &mut Manifold) -> Option<bool> {
    if a.max_element().max(b.max_element()) > 128.0 * a.min_element().min(b.min_element()) {
        return None;
    }
    let inv = pa.rot.transpose();
    let r = inv * pb.rot;
    let t = inv * (pb.pos - pa.pos);
    let abs = Mat3::from_cols(r.x_axis.abs(), r.y_axis.abs(), r.z_axis.abs());
    let da = a + abs * b - t.abs();
    let eps = (a.max_element() + b.max_element()) * 1e-6;
    if da.min_element() < -margin - eps {
        return Some(false);
    }
    let rt = r.transpose();
    let ta = rt * t;
    let db = b + abs.transpose() * a - ta.abs();
    let ia = minimum_face(da, t, a);
    let ib = minimum_face(db, ta, b);
    // Two hysteresis rules, both by eps. A's face is kept unless B's is deeper by more than eps, and an edge must beat
    // the chosen axis by eps.
    let (mut depth, mut axis) = if da[ia] <= db[ib] + eps { (da[ia], Axis::A(ia)) } else { (db[ib], Axis::B(ib)) };
    if depth < -margin - eps {
        return Some(false);
    }
    if depth <= eps {
        return None;
    }
    // Each lane tests one A edge against the same B edge. Resolve improving axes in their original order.
    let av = Vec3A::from(a);
    let offset = Vec3A::from(t);
    let (a1, a2) = (av.yzx(), av.zxy());
    let (t1, t2) = (offset.yzx(), offset.zxy());
    for j in 0..3 {
        let c = Vec3A::from(r.col(j));
        let (c1, c2) = (c.yzx(), c.zxy());
        let (raw, length2) = edge_lanes(j, (a1, a2), (t1, t2), (c1, c2), abs, b);
        let limit = depth - eps;
        let active = length2.cmpgt(Vec3A::splat(1e-12));
        let mut candidates = (active & (raw.cmple(Vec3A::splat(eps)) | (raw * raw).cmplt(length2 * (limit * limit)))).bitmask();
        while candidates != 0 {
            let i = candidates.trailing_zeros() as usize;
            candidates &= candidates - 1;
            let (raw, len2) = (raw[i], length2[i]);
            let current = depth - eps;
            if raw > eps && raw * raw >= current * current * len2 {
                continue;
            }
            let length = len2.sqrt();
            if raw < 0.0 && raw < -margin * length - eps {
                return Some(false);
            }
            let d = raw / length;
            if d <= eps {
                return None;
            }
            if d < depth - eps {
                depth = d;
                axis = Axis::Edge(i, j);
            }
        }
    }
    let clip_a = |i: usize, out: &mut Manifold| {
        face_contacts(a, Incident { half: b, rot: r, offset: t }, (i, if t[i] > 0.0 { 1.0 } else { -1.0 }), pa, false, margin, out)
    };
    let clip_b = |i: usize, out: &mut Manifold| {
        face_contacts(b, Incident { half: a, rot: rt, offset: -ta }, (i, if ta[i] > 0.0 { -1.0 } else { 1.0 }), pb, true, margin, out)
    };
    match axis {
        Axis::A(i) => clip_a(i, out),
        Axis::B(i) => clip_b(i, out),
        Axis::Edge(i, j) => {
            let u = Vec3::AXES[i];
            let v = r.col(j);
            let cross = u.cross(v);
            let det = cross.length_squared();
            if det < 1e-4 {
                return None;
            }
            let n = cross * (cross.dot(t).signum() / det.sqrt());
            let m = rt * (-n);
            let scale = a.max_element() + b.max_element();
            // With nearly parallel edges an axis tie can leave one
            // off-centre witness on a face supporting both ends.
            let gap = da[ia].min(db[ib]) - depth;
            let tied = gap <= 0.0001 * scale;
            if tied && (0..3).any(|k| r.col(k).abs().max_element() > 1.0 - 2.0 * f32::EPSILON) {
                let mut patch = Manifold::default();
                let (hit, edge) = if da[ia] <= db[ib] {
                    (clip_a(ia, &mut patch), pb.rot.col(j))
                } else {
                    (clip_b(ib, &mut patch), pa.rot.col(i))
                };
                if hit == Some(true) && patch.len == 2 {
                    // Use the clipped edge only when the axis difference
                    // fits within the depth variation along that edge.
                    let [p, q, ..] = patch.points;
                    let span = q.pos - p.pos;
                    if gap <= (p.depth - q.depth).abs() && span.cross(edge).length_squared() <= 1e-6 * span.length_squared() {
                        *out = patch;
                        return Some(true);
                    }
                }
            }
            if tied
                && n.cross(Vec3::AXES[n.abs().max_position()]).length_squared() < 1e-6
                && m.cross(Vec3::AXES[m.abs().max_position()]).length_squared() < 1e-6 {
                let (sa, sb) = (Shape::Box { half: a }, Shape::Box { half: b });
                let (fa, fb) = (super::poly::Frame::new(&sa, pa), super::poly::Frame::new(&sb, pb));
                let left = super::poly::Placed::new(&sa, &fa, pa, pa.pos);
                let right = super::poly::Placed::new(&sb, &fb, pb, pa.pos);
                if super::sat::flat_patch(left, right, (pa.rot * n).as_dvec3().normalize(), f64::from(depth), f64::from(margin), pa.pos, out) {
                    return Some(true);
                }
            }
            let mut left = n.signum() * a;
            left[i] = 0.0;
            let mut right = m.signum() * b;
            right[j] = 0.0;
            let right = t + r * right;
            let delta = right - left;
            let s = (delta[i] - v[i] * v.dot(delta)) / det;
            let q = v[i] * s - v.dot(delta);
            if s.abs() > a[i] + eps || q.abs() > b[j] + eps {
                return None;
            }
            let wa = left + u * s;
            let wb = right + v * q;
            if (wa - wb - depth * n).length_squared() > eps * eps {
                return None;
            }
            out.normal = pa.rot * n;
            out.points[0] = ContactPoint { pos: pa.pos + pa.rot * ((wa + wb) * 0.5), depth, id: feature_id(feature(n, i), feature(m, j)) };
            out.len = 1;
            Some(true)
        }
    }
}

/// The three edge axes A_i x B_j (lane i) for B's column `j` of `r`, unnormalized: their separation `raw` and squared
/// length, in `oriented`'s float32 order. `a12` and `t12` are A's half extents and the offset as (yzx, zxy), `c12` B's
/// column the same way.
fn edge_lanes(j: usize, (a1, a2): (Vec3A, Vec3A), (t1, t2): (Vec3A, Vec3A), (c1, c2): (Vec3A, Vec3A), abs: Mat3, b: Vec3) -> (Vec3A, Vec3A) {
    let k = (j + 1) % 3;
    let l = (j + 2) % 3;
    let rb = Vec3A::from(abs.col(l) * b[k] + abs.col(k) * b[l]);
    let length2 = c1 * c1 + c2 * c2;
    let raw = a1 * c2.abs() + a2 * c1.abs() + rb - (t2 * c1 - t1 * c2).abs();
    (raw, length2)
}

#[derive(Clone, Copy, Default)]
struct ClipVertex {
    p: Vec3,
    incident: u32,
    reference: u32,
}

struct Incident {
    half: Vec3,
    rot: Mat3,
    offset: Vec3,
}

fn face_contacts(a: Vec3, incident: Incident, face_normal: (usize, f32), pose: &Pose, reverse: bool, margin: f32, out: &mut Manifold) -> Option<bool> {
    let Incident { half: b, rot: r, offset: t } = incident;
    let (axis, sign) = face_normal;
    let n = Vec3::AXES[axis] * sign;
    let dir = r.transpose() * -n;
    let face = dir.abs().max_position();
    let j = (face + 1) % 3;
    let k = (face + 2) % 3;
    let mut first = [ClipVertex::default(); 9];
    let mut second = [ClipVertex::default(); 9];
    let (mut poly, mut next) = (&mut first, &mut second);
    let mut len = 4;
    let mut nearest_edge = f32::INFINITY;
    let center = t + r.col(face) * (b[face] * dir[face].signum());
    let edge1 = r.col(j) * b[j];
    let edge2 = r.col(k) * b[k];
    let incident_face = mask(face, dir[face]);
    for (q, (s, w)) in [(1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)].into_iter().enumerate() {
        poly[q] = ClipVertex { p: center + edge1 * s + edge2 * w, incident: incident_face | mask(j, s) | mask(k, w), reference: mask(axis, sign) };
    }
    for i in [(axis + 1) % 3, (axis + 2) % 3] {
        for side in [-1.0, 1.0] {
            let count = len;
            len = 0;
            if count == 0 {
                return None;
            }
            let bit = mask(i, side);
            let mut last = poly[count - 1];
            let mut old = a[i] - side * last.p[i];
            for &cur in &poly[..count] {
                let d = a[i] - side * cur.p[i];
                nearest_edge = nearest_edge.min(d.abs());
                if (d < 0.0 && old > 0.0) || (d > 0.0 && old < 0.0) {
                    next[len] = ClipVertex {
                        p: last.p + (cur.p - last.p) * (old / (old - d)),
                        incident: last.incident & cur.incident,
                        reference: (last.reference & cur.reference) | bit,
                    };
                    len += 1;
                }
                if d >= 0.0 {
                    next[len] = cur;
                    if d == 0.0 {
                        next[len].reference |= bit;
                    }
                    len += 1;
                }
                last = cur;
                old = d;
            }
            std::mem::swap(&mut poly, &mut next);
        }
    }
    let mut num = 0;
    let mut deep = 0;
    let mut max_depth = f32::NEG_INFINITY;
    // Provenance from the clipping edges already identifies ordinary intersections.
    // A face-wide contact keeps its clipping features through a real tilt. If only
    // the incident edge reaches the reference plane, its coincident end features still matter.
    let roundoff = 16.0 * f32::EPSILON;
    let near_edge = nearest_edge <= roundoff * (a.max_element() + b.max_element())
        && (a[axis] - sign * center[axis] < -margin || dir.cross(Vec3::AXES[face]).length_squared() <= roundoff * roundoff);
    for i in 0..len {
        let mut q = poly[i];
        if near_edge {
            q.reference = face_feature(a, axis, sign, q.p);
            q.incident = face_feature(b, face, dir[face], r.transpose() * (q.p - t));
        }
        let depth = a[axis] - q.p[axis] * sign;
        if depth < -margin {
            continue;
        }
        if depth > max_depth {
            deep = num;
            max_depth = depth;
        }
        poly[num] = q;
        num += 1;
    }
    if num == 0 {
        return None;
    }
    let mut indices = [0, 1, 2, 3];
    if num > 4 {
        // Use the physical feature order to resolve numerically tied depths in a flat patch.
        if dir.cross(Vec3::AXES[face]).length_squared() < 1e-6 {
            let band = 4.0 * f32::EPSILON * (a.max_element() + b.max_element());
            deep = (0..num).filter(|&j| a[axis] - poly[j].p[axis] * sign >= max_depth - band)
                .min_by_key(|&j| if reverse { (poly[j].incident, poly[j].reference) } else { (poly[j].reference, poly[j].incident) }).unwrap_or(deep);
        }
        let x = (axis + 1) % 3;
        let y = (axis + 2) % 3;
        let base = poly[deep].p;
        let before = if deep == 0 { num - 1 } else { deep - 1 };
        let after = if deep + 1 == num { 0 } else { deep + 1 };
        let mut projected = [Vec2::ZERO; 9];
        let (mut far, mut distance) = (deep, 0.0);
        for (j, q) in poly[..num].iter().enumerate() {
            let v = Vec2::new(q.p[x] - base[x], q.p[y] - base[y]);
            projected[j] = v;
            if j != before && j != after && v.length_squared() > distance {
                distance = v.length_squared();
                far = j;
            }
        }
        // Keep the deepest point and its longest interior diagonal. The maximum-area quadrilateral on that diagonal
        // uses the vertex furthest from it on each side.
        let (mut low, mut high, mut left, mut right) = (0.0, 0.0, deep, deep);
        for (j, v) in projected[..num].iter().enumerate() {
            let area = projected[far].perp_dot(*v);
            if area < low {
                low = area;
                left = j;
            } else if area > high {
                high = area;
                right = j;
            }
        }
        if left == deep || right == deep {
            return None;
        }
        indices = [deep, left, far, right];
    }
    let count = num.min(4);
    for (i, &j) in indices[..count].iter().enumerate() {
        let q = poly[j];
        let depth = a[axis] - q.p[axis] * sign;
        let id = if reverse { feature_id(q.incident, q.reference) } else { feature_id(q.reference, q.incident) };
        if out.points[..i].iter().any(|p| p.id == id) {
            return None;
        }
        out.points[i] = ContactPoint { pos: pose.pos + pose.rot * (q.p + n * (depth * 0.5)), depth, id };
    }
    out.normal = pose.rot * (if reverse { -n } else { n });
    out.len = count as u8;
    Some(true)
}

pub(super) fn boxes(a: Vec3, pa: &Pose, b: Vec3, pb: &Pose, margin: f32, out: &mut Manifold) -> bool {
    if pa.rot != pb.rot {
        return oriented(a, pa, b, pb, margin, out)
            .unwrap_or_else(|| super::sat::collide(&Shape::Box { half: a }, pa, &Shape::Box { half: b }, pb, margin, out));
    }
    // In a common frame the contact rectangle is the intersection of two intervals in each tangent direction.
    let delta = pa.rot.transpose() * (pb.pos - pa.pos);
    let lower = (-a).max(delta - b);
    let upper = a.min(delta + b);
    let gaps = delta.abs() - (a + b);
    let sep = gaps.max(Vec3::ZERO);
    let dist2 = sep.length_squared();
    if dist2 > margin * margin {
        return false;
    }
    // Studio 0.747 measure-contact/overlap: a centered box exits at -X, and an X/Z tie exits at -Z.
    let axis = if gaps.z >= gaps.x.max(gaps.y) { 2 } else if gaps.y >= gaps.x { 1 } else { 0 };
    let signs = Vec3::select(delta.cmpgt(Vec3::ZERO), Vec3::ONE, Vec3::NEG_ONE);
    let n = if dist2 > 0.0 { sep * signs / dist2.sqrt() } else { Vec3::AXES[axis] * signs[axis] };
    let depth = if dist2 > 0.0 { -dist2.sqrt() } else { -gaps[axis] };
    let mut fixed = sep.cmpgt(Vec3::ZERO).bitmask() | (1 << axis);
    let mut low = lower;
    let mut high = upper;
    for k in 0..3 {
        if fixed & (1 << k) != 0 {
            let mid = 0.5 * (signs[k] * a[k] + delta[k] - signs[k] * b[k]);
            low[k] = mid;
            high[k] = mid;
        } else if low[k] == high[k] {
            fixed |= 1 << k;
        }
    }
    let normal = pa.rot * n;
    out.normal = normal;
    let mut len = 0;
    for mask in 0..8 {
        if mask & fixed != 0 {
            continue;
        }
        let mut p = low;
        let mut fa = 0u32;
        let mut fb = 0u32;
        for k in 0..3 {
            let bit = 1 << k;
            if mask & bit != 0 {
                p[k] = high[k];
            }
            if fixed & bit != 0 {
                fa |= bit << (if signs[k] < 0.0 { 3 } else { 0 });
                fb |= bit << (if signs[k] > 0.0 { 3 } else { 0 });
            } else if mask & bit == 0 {
                if -a[k] >= delta[k] - b[k] - 16.0 * f32::EPSILON * a[k] {
                    fa |= bit << 3;
                }
                if delta[k] - b[k] >= -a[k] - 16.0 * f32::EPSILON * b[k] {
                    fb |= bit << 3;
                }
            } else {
                if a[k] <= delta[k] + b[k] + 16.0 * f32::EPSILON * a[k] {
                    fa |= bit;
                }
                if delta[k] + b[k] <= a[k] + 16.0 * f32::EPSILON * b[k] {
                    fb |= bit;
                }
            }
        }
        out.points[len] = ContactPoint { pos: pa.pos + pa.rot * p, depth, id: feature_id(fa, fb) };
        len += 1;
    }
    out.len = len as u8;
    true
}
