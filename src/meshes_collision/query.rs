//! Casts against the original, scaled mesh pieces.
use std::rc::Rc;
use glam::{Affine3A, DVec3, Mat3, Vec3};
use crate::{InstanceId, State};
use crate::world::{frame, physics::collide::{self, Pose, Shape}, query::{Hit, Shape as QueryShape, Solid}};
use crate::world::broadphase::Entry;
use super::Piece;
use collide::Proximity;

/// A compound retains the local vertices shared by every part with the same collision stream.
enum Parts {
    One(Shape),
    Hulls(Rc<[Piece]>, Vec3),
}

struct Body {
    parts: Parts,
    pose: Pose,
}

fn pose(frame: &Affine3A) -> Pose {
    Pose { pos: frame::translation(frame), rot: Mat3::from(frame.matrix3) }
}

impl Body {
    fn mesh(state: &State, solid: &Solid) -> Option<Self> {
        let QueryShape::Box(half) = solid.shape else { return None };
        let parts = if let Some((geometry, scale)) = super::geometry(state, solid.part, half * 2.0) {
            Parts::Hulls(geometry, scale)
        } else {
            let physical = super::box_half(state, solid.part, half);
            if physical == half { return None; }
            Parts::One(Shape::Box { half: physical })
        };
        Some(Self { parts, pose: pose(&solid.frame) })
    }

    fn primitive(solid: &Solid) -> Self {
        let shape = match solid.shape {
            QueryShape::Box(half) | QueryShape::Truss(half) => Shape::Box { half },
            QueryShape::Ball(r) => Shape::Ball { r },
            QueryShape::Cylinder(half_len, r) => Shape::Cylinder { r, half_len },
            QueryShape::Wedge(half) => Shape::Wedge { half },
            QueryShape::CornerWedge(half) => Shape::CornerWedge { half },
        };
        Self { parts: Parts::One(collide::query_primitive(shape)), pose: pose(&solid.frame) }
    }

    fn sphere(center: Vec3, radius: f32) -> Self {
        Self { parts: Parts::One(Shape::Ball { r: radius }), pose: Pose { pos: center, rot: Mat3::IDENTITY } }
    }

    fn block(frame: &Affine3A, size: Vec3) -> Self {
        Self { parts: Parts::One(collide::query_primitive(Shape::Box { half: size.abs() * 0.5 })), pose: pose(frame) }
    }

    fn any(&self, mut visit: impl FnMut(&Shape) -> bool) -> bool {
        match &self.parts {
            Parts::One(shape) => visit(shape),
            Parts::Hulls(pieces, scale) => pieces.iter().any(|piece| visit(&Shape::Hull { hull: piece.hull.clone(), scale: *scale })),
        }
    }

    fn sweep(&self, target: &Self, part: InstanceId, path: Vec3, margin: f64) -> Option<Hit> {
        let path = path.as_dvec3();
        let length = path.length();
        if length == 0.0 || !length.is_finite() { return None; }
        if matches!(self.parts, Parts::One(Shape::Ball { r: 0.0 }))
            && let Parts::Hulls(pieces, scale) = &target.parts {
            let rotation = target.pose.rot.as_dmat3();
            let origin = rotation.transpose() * (self.pose.pos.as_dvec3() - target.pose.pos.as_dvec3());
            if let Some(hit) = parallel_sheet_cast(pieces, *scale, origin, rotation.transpose() * path) {
                return hit.map(|(t, n, p)| Hit { part, material: None, distance: (length * t) as f32,
                    normal: (rotation * n).as_vec3(), position: (target.pose.pos.as_dvec3() + rotation * p).as_vec3() });
            }
        }
        let mut best: Option<(f64, Hit)> = None;
        self.any(|a| target.any(|b| {
            let proximity = |t, exact| {
                let distance = if exact { collide::closest_features } else { collide::proximity };
                let mut sample = distance(a, &self.pose, path * t, b, &target.pose)?;
                sample.distance -= margin;
                sample.plane_gap -= margin;
                Some(sample)
            };
            let contact = if matches!(a, Shape::Ball { r: 0.0 }) && matches!(b, Shape::Hull { .. }) {
                collide::point_cast(b, &target.pose, self.pose.pos.as_dvec3(), path)
            } else {
                first_contact(path, length, proximity)
            };
            if let Some((t, normal, position)) = contact
                && best.as_ref().is_none_or(|(before,_)| t < *before) {
                let normal = normal.as_vec3();
                let position = self.rectangular_contact(a, target, b, path * t, normal).unwrap_or_else(|| position.as_vec3());
                best = Some((t, Hit { part, position, normal, distance: (length * t) as f32, material: None }));
            }
            false
        }));
        best.map(|(_, hit)| hit)
    }
}

const CONTACT_EPS: f64 = 1e-8;

#[doc(hidden)]
pub fn first_contact(
    path: DVec3, length: f64, mut proximity: impl FnMut(f64, bool) -> Option<Proximity>,
) -> Option<(f64, DVec3, DVec3)> {
    let mut t = 0.0;
    let mut sample = proximity(t, false)?;
    if !sample.distance.is_finite() || sample.distance <= CONTACT_EPS { return None; }
    for _ in 0..64 {
        // A simplex witness is an upper distance. Only a separating support plane certifies
        // how far the shape can travel without contact.
        if sample.plane_gap <= CONTACT_EPS { break; }
        let closing = -path.dot(sample.normal);
        if closing <= 0.0 { return None; }
        let next = t + sample.plane_gap / closing;
        if next >= 1.0 { return None; }
        if !next.is_finite() || next <= t { break; }
        let at = proximity(next, false)?;
        if at.distance <= CONTACT_EPS {
            // At a vertex the limiting exterior normal is the one the approaching ray sees.
            let exterior = next - ((next - t) * 0.5).min(1e-5 / length);
            let near = proximity(exterior, false)?;
            return Some((next, near.normal, near.target));
        }
        t = next;
        sample = at;
    }
    // Squared distance between two convex sets is convex along a translation. Outside contact,
    // its derivative has the sign of the path dotted with their exact closest-feature normal.
    // Bracket the minimum (or the earliest contact) when the fast support planes stop advancing.
    let (mut lo, mut hi) = (t, 1.0);
    let mut contact = None;
    for _ in 0..64 {
        let mid = (lo + hi) * 0.5;
        if mid == lo || mid == hi { break; }
        let at = proximity(mid, true)?;
        if at.distance <= CONTACT_EPS {
            hi = mid;
            contact = Some((mid, at.normal, at.target));
        } else if path.dot(at.normal) < 0.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    contact.or_else(|| {
        let mid = (lo + hi) * 0.5;
        let at = proximity(mid, true)?;
        (mid < 1.0 && at.distance <= CONTACT_EPS + length * (hi - lo)).then_some((mid, at.normal, at.target))
    })
}

#[derive(Clone, Copy)]
struct Rectangle {
    center: Vec3,
    half: Vec3,
}

impl Rectangle {
    fn world_frame(self, pose: &Pose, translation: DVec3) -> Affine3A {
        let center = pose.pos.as_dvec3() + translation + (pose.rot * self.center).as_dvec3();
        Affine3A::from_mat3_translation(pose.rot, center.as_vec3())
    }
}

/// Each axis chooses the low or high endpoint. A vertex inside an edge or face contributes
/// no corner. Zero-width axes use their low endpoint only.
fn corners(vertices: &[Vec3], min: Vec3, max: Vec3) -> u8 {
    let mut mask = 0;
    for &vertex in vertices {
        let mut code = 0;
        let mut at_corner = true;
        for i in 0..3 {
            if vertex[i] != min[i] {
                if vertex[i] != max[i] { at_corner = false; break; }
                code |= 1 << i;
            }
        }
        if at_corner { mask |= 1 << code; }
    }
    mask
}

fn raw_bounds<'a>(vertices: impl Iterator<Item = &'a Vec3>) -> (Vec3, Vec3) {
    vertices.fold((Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
        |(lo, hi), &p| (lo.min(p), hi.max(p)))
}

fn rectangle(min: Vec3, max: Vec3, scale: Vec3) -> Rectangle {
    Rectangle { center: (min + max) * 0.5 * scale, half: (max - min) * 0.5 * scale }
}

/// The two explicit triangles of the 6-by-3 sheet give the same contact position as the
/// complete rectangle. They must share a diagonal, cover all four corners and be coplanar.
fn rectangular_sheet(pieces: &[Piece], scale: Vec3) -> Option<Rectangle> {
    let [a, b] = pieces else { return None };
    let (a, b) = (a.hull.vertices(), b.hull.vertices());
    if a.len() != 3 || b.len() != 3 { return None; }
    let (min, max) = raw_bounds(a.iter().chain(b.iter()));
    let dimensions = min.cmpne(max).bitmask() as u8;
    if dimensions.count_ones() != 2 { return None; }
    let (a, b) = (corners(a, min, max), corners(b, min, max));
    let shared = a & b;
    if (a | b).count_ones() != 4 || shared.count_ones() != 2 { return None; }
    let first = shared.trailing_zeros() as u8;
    let last = 7 - shared.leading_zeros() as u8;
    ((first ^ last) == dimensions).then(|| rectangle(min, max, scale))
}

/// On an individual flat triangle, every accepted parallel native cast landed on the
/// projected entry edge. Float support iteration can accept a later point inside the face.
fn single_sheet_cast(
    piece: &Piece, scale: Vec3, start: DVec3, path: DVec3,
) -> Option<Option<(f64, DVec3, DVec3)>> {
    if piece.hull.faces().len() != 2 { return None; }
    let n = (piece.hull.normals()[0] / scale.as_dvec3()).try_normalize()?;
    if path.dot(n) != 0.0 { return None; }
    let plane = piece.hull.vertices()[0].as_dvec3() * scale.as_dvec3();
    let offset = (start - plane).dot(n);
    if offset == 0.0 { return None; }
    let shape = Shape::Hull { hull: piece.hull.clone(), scale };
    let Some(raw) = collide::point_cast(&shape, &Pose::IDENTITY, start, path) else { return Some(None) };
    let projected = start - n * offset;
    let Some((t, axis, p)) = collide::point_cast_axis(&shape, &Pose::IDENTITY, projected, path) else { return Some(Some(raw)) };
    let roundoff = 8.0 * f64::from(f32::EPSILON) * projected.abs().max(path.abs()).max_element().max(1.0);
    if raw.2.distance_squared(p) <= roundoff * roundoff { return Some(Some(raw)); }
    Some((axis + n * offset).try_normalize().map(|normal| (t, normal, p)))
}

/// A parallel point cast sees the exposed edge of a pair of triangles that tile one rectangle.
/// At that edge the native cutoff includes the float residual along the edge's support plane.
/// A later witness on the shared diagonal is inside the sheet and cannot be the entry contact.
/// The outer option identifies casts with a projected entry on this sheet.
pub(super) fn parallel_sheet_cast(
    pieces: &[Piece], scale: Vec3, start: DVec3, path: DVec3,
) -> Option<Option<(f64, DVec3, DVec3)>> {
    if let [piece] = pieces { return single_sheet_cast(piece, scale, start, path); }
    let sheet = rectangular_sheet(pieces, scale)?;
    let flat = sheet.half.abs().min_position();
    let centre = sheet.center.as_dvec3();
    let half = sheet.half.as_dvec3();
    let offset = start[flat] - centre[flat];
    if path[flat] != 0.0 { return None; }
    let axes = [(flat + 1) % 3, (flat + 2) % 3];
    // All 66 native starts projected inside the rectangle missed. Its shared diagonal
    // becomes a hittable edge when the second triangle is queried by itself.
    if axes.iter().all(|&i| (start[i] - centre[i]).abs() < half[i]) { return Some(None); }
    if offset == 0.0 { return None; }
    let mut projected = start;
    projected[flat] = centre[flat];
    let mut time = 0.0;
    let mut edge = None;
    for i in axes {
        let distance = projected[i] - centre[i];
        if distance.abs() > half[i] && distance * path[i] < 0.0 {
            let t = (distance.signum() * half[i] - distance) / path[i];
            if t > time { time = t; edge = Some(i); }
        }
    }
    let edge = edge?;
    let tangent = 3 - flat - edge;
    let entry = projected + time * path;
    if time >= 1.0 || (entry[tangent] - centre[tangent]).abs() > half[tangent] { return Some(None); }
    let hit = pieces.iter().filter_map(|piece| {
        let shape = Shape::Hull { hull: piece.hull.clone(), scale };
        let (t, axis, p) = collide::point_cast_axis(&shape, &Pose::IDENTITY, projected, path)?;
        Some((t, axis, p, shape))
    }).min_by(|a,b| a.0.total_cmp(&b.0));
    let Some((t, mut axis, p, shape)) = hit else { return Some(None) };
    let residual = f64::from(entry[tangent] as f32 - p[tangent] as f32);
    let support = centre[tangent] + residual.signum() * half[tangent];
    let roundoff = -residual * (entry[tangent] - support);
    if offset * offset > f64::from(f32::EPSILON).max(roundoff) { return Some(None); }
    // Preserve the original witness when it lies on the leading edge. A cast from a few ULPs
    // out of plane can converge to an interior triangle after it has passed that edge.
    let edge_precision = 4.0 * f64::from(f32::EPSILON) * (centre[edge].abs() + half[edge]).max(1.0);
    if let Some(raw) = collide::point_cast(&shape, &Pose::IDENTITY, start, path)
        && (raw.2[edge] - entry[edge]).abs() <= edge_precision {
        return Some(Some(raw));
    }
    axis[flat] += offset;
    Some(axis.try_normalize().map(|n| (t, n, p)))
}

/// The 216 tetrahedron-on-block readings place the tangent witness using the spans of
/// the two supporting faces. The interpolated point must still lie on the finite polygon.
fn axis_face(shape: &Shape, direction: Vec3) -> Option<Rectangle> {
    let Shape::Hull { hull, scale } = shape else { return None };
    let axis = direction.abs().max_position();
    if direction[axis].abs() < 1.0 - 1e-6 { return None; }
    let face = hull.normals().iter().position(|n| n[axis] * f64::from(direction[axis].signum()) >= 1.0 - 1e-12)?;
    let (min, max) = raw_bounds(hull.faces()[face].iter().map(|&i| &hull.vertices()[i as usize]));
    (min[axis] == max[axis]).then(|| rectangle(min, max, *scale))
}

fn contains_witness(shape: &Shape, pose: &Pose, travel: DVec3, p: Vec3) -> bool {
    let point = Pose { pos: p, ..Pose::IDENTITY };
    let precision = f64::from(4.0 * f32::EPSILON * p.abs().max_element().max(1.0));
    collide::proximity(&Shape::Ball { r: 0.0 }, &point, -travel, shape, pose)
        .is_some_and(|sample| sample.distance <= precision)
}

impl Body {
    fn rectangle(&self, shape: &Shape) -> Option<Rectangle> {
        if let Parts::One(Shape::Box { half }) = &self.parts {
            return Some(Rectangle { center: Vec3::ZERO, half: *half });
        }
        let Shape::Hull { hull, scale } = shape else { return None };
        let vertices = hull.vertices();
        let (min, max) = raw_bounds(vertices.iter());
        let count = 1u32 << min.cmpne(max).bitmask().count_ones();
        if corners(vertices, min, max).count_ones() == count {
            return Some(rectangle(min, max, *scale));
        }
        if let Parts::Hulls(pieces, scale) = &self.parts { rectangular_sheet(pieces, *scale) } else { None }
    }

    fn rectangular_contact(&self, a: &Shape, other: &Self, b: &Shape, travel: DVec3, normal: Vec3) -> Option<Vec3> {
        let complete_a = self.rectangle(a);
        let complete_b = other.rectangle(b);
        let moving = complete_a.or_else(|| axis_face(a, self.pose.rot.transpose() * -normal))?;
        let target = complete_b.or_else(|| axis_face(b, other.pose.rot.transpose() * normal))?;
        let position = crate::world::query::box_hit_position(
            &moving.world_frame(&self.pose, travel), moving.half, normal,
            &target.world_frame(&other.pose, DVec3::ZERO), target.half.abs(),
        )?;
        if complete_a.is_none() && !contains_witness(a, &self.pose, travel, position)
            || complete_b.is_none() && !contains_witness(b, &other.pose, DVec3::ZERO, position) { return None; }
        Some(position)
    }
}

/// An ordinary ray, sphere, block or part keeps its established query when the indexed target
/// is also a primitive. A mesh in either argument supplies its actual convex pieces.
struct Query {
    body: Body,
    mesh: bool,
}

impl Query {
    fn for_part(state: &State, solid: &Solid) -> Option<Self> {
        let meshes = state.mesh_collision.as_ref()?;
        if !super::has_indexed_meshes(state) && !meshes.is_mesh(state, solid.part) { return None; }
        Some(match Body::mesh(state, solid) {
            Some(body) => Self { body, mesh: true },
            None => Self { body: Body::primitive(solid), mesh: false },
        })
    }

    fn for_sphere(state: &State, center: Vec3, radius: f32) -> Option<Self> {
        state.mesh_collision.as_ref()?;
        Some(Self { body: Body::sphere(center, radius), mesh: false })
    }

    fn for_block(state: &State, frame: &Affine3A, size: Vec3) -> Option<Self> {
        state.mesh_collision.as_ref()?;
        Some(Self { body: Body::block(frame, size), mesh: false })
    }

    fn may_use(&self, state: &State, target: &Solid) -> bool {
        self.mesh || (matches!(target.shape, QueryShape::Box(_))
            && state.mesh_collision.as_ref().is_some_and(|meshes| meshes.is_mesh(state, target.part)))
    }

    /// The caller handles a pair of ordinary primitives. Otherwise run the shape query in its original argument order.
    fn with_target<T>(
        &self, state: &State, target: &Solid, test: impl FnOnce(&Body, &Body) -> T,
    ) -> Option<T> {
        if !self.may_use(state, target) { return None; }
        if let Some(other) = Body::mesh(state, target) {
            Some(test(&self.body, &other))
        } else if self.mesh {
            Some(test(&self.body, &Body::primitive(target)))
        } else {
            None
        }
    }
}

impl Query {
    /// Keep the grid's order for distance ties. Contiguous primitive candidates share the
    /// usual cast, so its prepared box or wedge is reused across the entire run.
    fn cast(&self, state: &State, near: &[(InstanceId, Entry)], path: Vec3, except: Option<InstanceId>,
        sees: impl Fn(InstanceId, &Entry) -> bool, primitive: impl Fn(&[(InstanceId, Entry)]) -> Option<Hit>,
    ) -> Option<Hit> {
        let mut best: Option<Hit> = None;
        let mut keep = |candidate: Option<Hit>| {
            if let Some(hit) = candidate && best.is_none_or(|old| hit.distance < old.distance) { best = Some(hit); }
        };
        let mut start = 0;
        for (index, (part, entry)) in near.iter().enumerate() {
            let Some(hit) = self.with_target(state, &entry.solid, |a, b| {
                if Some(*part) == except || !sees(*part, entry) { return None; }
                a.sweep(b, *part, path, 0.0)
            }) else { continue };
            if start < index { keep(primitive(&near[start..index])); }
            keep(hit);
            start = index + 1;
        }
        if start < near.len() { keep(primitive(&near[start..])); }
        best
    }
}

/// Sweep a rounded convex probe against the target's collision geometry, including mesh pieces.
pub(crate) fn hull_probe(state: &State, frame: &Affine3A, shape: Shape, path: Vec3, margin: f64)
    -> impl Fn(&Solid) -> Option<Hit> {
    let probe = Body { parts: Parts::One(shape), pose: pose(frame) };
    move |solid| {
        let target = Body::mesh(state, solid).unwrap_or_else(|| {
            let mut target = Body::primitive(solid);
            if let Parts::One(Shape::Box { half }) = &mut target.parts {
                *half = half.max(Vec3::splat(0.025));
            }
            target
        });
        probe.sweep(&target, solid.part, path, margin)
    }
}

pub(crate) enum Sweep<'a> {
    Sphere(Vec3, f32),
    Block(&'a Affine3A, Vec3),
    Part(&'a Solid),
}

impl Sweep<'_> {
    pub(crate) fn cast(&self, state: &State, near: &[(InstanceId, Entry)], path: Vec3,
        sees: impl Fn(InstanceId, &Entry) -> bool, primitive: impl Fn(&[(InstanceId, Entry)]) -> Option<Hit>,
    ) -> Option<Hit> {
        // A detached mesh can be the moving subject even when every indexed part is primitive.
        if !matches!(self, Self::Part(_)) && !super::has_indexed_meshes(state) { return primitive(near); }
        let (moving, except) = match *self {
            Self::Sphere(center, r) => (Query::for_sphere(state, center, r), None),
            Self::Block(frame, size) => (Query::for_block(state, frame, size), None),
            Self::Part(solid) => (Query::for_part(state, solid), Some(solid.part)),
        };
        match moving {
            Some(moving) if moving.mesh || super::has_indexed_meshes(state) => moving.cast(state, near, path, except, sees, primitive),
            _ => primitive(near),
        }
    }
}
