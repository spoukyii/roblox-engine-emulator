//! Floor samples in the root's horizontal frame. Geometry comes from the solver at the
//! current substep, including unanchored supports and parts carried by another assembly.
use glam::{Affine3A, Vec3};
use crate::{InstanceId, State, world::{convex, query}};
use super::super::broad::GeometryOwner;
use super::super::{body::{Collider, FloorGeometry}, collide::{Pose, Shape}, contact::Material, rows::{BodyId, Step}};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::humanoid::floor::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::physics::humanoid::floor::in_engine;
pub(crate) use in_kinds::{Sensor, Surface, WalkPlane};
#[doc(hidden)]
pub use in_kinds::Observation;
use crate::world::physics::humanoid::floor::in_engine::SensorInEngine as _;

#[doc(hidden)]
pub struct Footprint {
    #[doc(hidden)]
    pub centre: Vec3,
    #[doc(hidden)]
    pub right: Vec3,
    #[doc(hidden)]
    pub back: Vec3,
    #[doc(hidden)]
    pub half: Vec3,
    #[doc(hidden)]
    pub reach: f32,
    #[doc(hidden)]
    pub front: f32,
}

/// Studio 0.747 support-limits: both rigs held on seven of 25 signed peg centers.
/// Their two-stud wide, one-stud deep roots held straight lips to X=0.80 and Z=0.40.
const SAMPLES: [(f32, f32); 7] = [(0.0, 0.0), (0.0, -0.8), (0.0, 0.8),
    (-0.8, -0.8), (-0.8, 0.8), (0.8, -0.8), (0.8, 0.8)];

// slope-seam-samples and slope-seam-dimensions: five equally weighted rays
// span 0.8 root depths on either side of the centre for both rig types.
const WALK_OFFSETS: [f32; 5] = [-1.0, -0.5, 0.0, 0.5, 1.0];

impl Footprint {
    // All yaw angles fit in the sum of half-extents. The five walk rays
    // extend 0.8 full root depths to either side (slope-seam-dimensions).
    #[doc(hidden)]
    pub fn radius(half: Vec3) -> f32 { (half.x + half.z).max(1.6 * half.z) }

    // step-dimensions: the support sensor starts at 80% of the root half-height.
    pub(super) fn min_depth(half_height: f32) -> f32 { half_height * 0.8 }

    // The box fast case in sense includes the lower boundary within one epsilon.
    pub(super) fn within_box(depth: f32, minimum: f32, reach: f32) -> bool {
        depth >= minimum - f32::EPSILON && depth < reach
    }

    pub fn from_pose(pose: super::super::collide::Pose, size: Vec3, reach: f32, front: f32) -> Self {
        let back = Vec3::new(pose.rot.z_axis.x, 0.0, pose.rot.z_axis.z).normalize_or(Vec3::Z);
        Self { centre: pose.pos, right: Vec3::Y.cross(back), back, half: size * 0.5, reach, front }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sense(&self, step: &Step<'_>, owner: impl Into<GeometryOwner>, sensor: Sensor, facing: Vec3, can_step: bool, sample_walk: bool, sample_ledge: bool) -> Observation {
        let owner = owner.into();
        let mut extent = self.right.abs() * self.half.x + self.back.abs() * self.half.z;
        if sample_ledge { extent = extent.max(self.walk_span().abs()); }
        let leading = facing * (facing.dot(self.right).abs() * self.half.x + facing.dot(self.back).abs() * self.half.z);
        if can_step { extent = extent.max(leading.abs()); }
        let face = self.centre - self.back * self.front;
        let bounds = match owner { GeometryOwner::Body(id) => step.geometry_bounds(id), GeometryOwner::World(_) => None };
        let (body_lo, body_hi) = bounds.unwrap_or((self.centre, self.centre));
        let lo = ((self.centre - extent).min(face) - Vec3::Y * self.reach).min(body_lo);
        let hi = ((self.centre + extent).max(face) + Vec3::Y * self.half.y).max(body_hi);
        let mut hits = [None; SAMPLES.len()];
        let mut flat: Option<Surface> = None;
        let mut flat_level = u8::MAX;
        let mut hit_levels = [u8::MAX; SAMPLES.len()];
        let mut flat_margin = 0.0;
        let mut tread: Option<Surface> = None;
        let mut possible_ladder = false;
        let mut possible_slope = false;
        let mut possible_ledge = false;
        let mut clear = true;
        // step-dimensions: a four-stud standing height allowed a 3.2-stud step
        // with a two-stud root, and a 2.4-stud step with a four-stud root.
        let min_depth = Self::min_depth(self.half.y);
        step.visit_floor_geometry(owner, lo, hi, |piece| {
            if !sensor.allows(piece) { return; }
            if clear {
                let (lo, hi) = step.collider_bounds(piece);
                clear = !(lo.cmple(body_hi).all() && hi.cmpge(body_lo).all());
            }
            let Some((pose, surface)) = FloorRay::for_piece(step, piece) else { return };
            let level = tie_level(step, piece);
            let inverse = pose.rot.transpose();
            let local = inverse * (self.centre - pose.pos);
            if sample_ledge {
                if let FloorRay::Primitive(Shape::Box { half }) = &surface && pose.rot.y_axis.y.abs() == 1.0 {
                    // A box that reaches under all five walk rays gives them one height. One that ends among them is a ledge.
                    let span = (inverse * self.walk_span()).abs();
                    possible_ledge |= local.x.abs() + span.x >= half.x || local.z.abs() + span.z >= half.z;
                } else { possible_slope |= sample_walk; }
            }
            let d = inverse * (Vec3::NEG_Y * self.reach);
            let x = inverse * (self.right * self.half.x);
            let z = inverse * (self.back * self.half.z);
            if let FloorRay::Primitive(Shape::Box { half }) = &surface && pose.rot.y_axis.y == 1.0 {
                let depth = local.y - half.y;
                let extent = (x.abs() + z.abs()) * 0.8;
                if local.x.abs() + extent.x < half.x && local.z.abs() + extent.z < half.z
                    && Self::within_box(depth, min_depth, self.reach) {
                    // All samples meet the same plane. Resolve a wide floor once per rig.
                    let point = self.centre - Vec3::Y * depth;
                    if flat.is_none_or(|s| s.height < point.y || s.height == point.y && level < flat_level) {
                        flat_level = level;
                        if sensor.pair_margin {
                            let radius = Self::radius(self.half);
                            flat_margin = (half.x - local.x.abs()).min(half.z - local.z.abs()) - radius;
                        }
                        flat = Some(Surface { body: piece.body, part: piece.part, point, height: point.y, normal: Vec3::Y,
                            friction: walking_friction(piece.material),
                            material: sensor.material(step.state, piece) });
                    }
                    return;
                }
            }
            possible_ladder |= self.front > 0.0;
            // In support-limits a walker climbs a 2.200-stud riser from a flat
            // approach. A torso can meet its front wall before the seven standing
            // samples reach the tread. Test the leading face for a higher tread
            // only while walking on an existing floor.
            if can_step && leading != Vec3::ZERO
                && let Some((t, n)) = surface.cast(step.state, local + inverse * leading, d) {
                let point = self.centre + leading - Vec3::Y * (t * self.reach);
                let normal = pose.rot * n;
                if normal.y == 1.0 && point.y <= self.centre.y - min_depth + f32::EPSILON
                    && tread.is_none_or(|s| s.height < point.y) {
                    tread = Some(Surface { body: piece.body, part: piece.part, point, height: point.y, normal,
                        friction: walking_friction(piece.material),
                        material: sensor.material(step.state, piece) });
                }
            }
            for ((hit, hit_level), (rx, rz)) in hits.iter_mut().zip(hit_levels.iter_mut()).zip(SAMPLES) {
                let Some((t, n)) = surface.cast(step.state, local + x * rx + z * rz, d) else { continue };
                let normal = pose.rot * n;
                if normal.y <= 0.0 { continue; }
                let offset = self.right * (self.half.x * rx) + self.back * (self.half.z * rz);
                let point = self.centre + offset - Vec3::Y * (t * self.reach);
                if point.y > self.centre.y - min_depth + f32::EPSILON { continue; }
                if hit.as_ref().is_some_and(|s: &Surface| s.point.y > point.y || s.point.y == point.y && *hit_level <= level) { continue; }
                *hit_level = level;
                // On an incline, extend the sampled face to the root's centre. A centred
                // 25-degree slab gave the same three-stud clearance as the flat floor.
                let height = point.y + normal.dot(offset) / normal.y;
                *hit = Some(Surface { body: piece.body, part: piece.part, point, height, normal,
                    friction: walking_friction(piece.material),
                    material: sensor.material(step.state, piece) });
            }
        });
        // On the 75-degree approach both native takes kept Concrete through the
        // frame crossing X=0. An uphill toe sample can be higher even though
        // its sloping face projects below the pavement directly under the root.
        let centre = flat.into_iter().chain(hits[0]).reduce(|a, b| if b.height > a.height { b } else { a });
        let floor = flat.into_iter().chain(hits.into_iter().flatten()).reduce(|a, b| if b.point.y > a.point.y && b.part != a.part { b } else { a });
        let floor = floor.map(|sample| {
            let base = centre.filter(|s| s.height > sample.height).unwrap_or(sample);
            tread.filter(|s| s.part != base.part && s.height > base.height).unwrap_or(base)
        });
        let walk_plane = if (possible_slope || possible_ledge) && floor.is_some() {
            self.walk_plane(step, owner, sensor, min_depth).map(|plane| {
                let level = plane.flat && floor.is_some_and(|s| (s.height - plane.height).abs() <= 0.0001);
                WalkPlane { level, ..plane }
            }).filter(|plane| possible_slope || plane.ledge())
        } else { None };
        // A toe can already be over a riser while the root still faces its wall.
        let wall_floor = centre.filter(|s| possible_ladder && s.normal == Vec3::Y && step.inverse_mass(s.body) == 0.0
            && step.velocities(s.body) == (Vec3::ZERO, Vec3::ZERO)).map(|s| s.height);
        Observation { floor, walk_plane, wall_floor, possible_ladder, clear, flat_margin }
    }

    fn walk_span(&self) -> Vec3 { self.back * (1.6 * self.half.z) }

    fn walk_plane(&self, step: &Step<'_>, owner: GeometryOwner, sensor: Sensor, min_depth: f32) -> Option<WalkPlane> {
        let span = self.walk_span();
        let radius = span.abs();
        let direction = Vec3::NEG_Y * self.reach;
        let mut hits: [Option<(f32, Vec3, BodyId)>; WALK_OFFSETS.len()] = [None; WALK_OFFSETS.len()];
        step.visit_floor_geometry(owner, self.centre - radius + direction, self.centre + radius, |piece| {
            if !sensor.allows(piece) { return; }
            let Some((pose, surface)) = FloorRay::for_piece(step, piece) else { return };
            let inverse = pose.rot.transpose();
            let centre = inverse * (self.centre - pose.pos);
            let back = inverse * span;
            let down = inverse * direction;
            for (hit, offset) in hits.iter_mut().zip(WALK_OFFSETS) {
                let Some((t, n)) = surface.cast(step.state, centre + back * offset, down) else { continue };
                let normal = pose.rot * n;
                if normal.y > 0.0 && t * self.reach >= min_depth - f32::EPSILON
                    && hit.is_none_or(|(previous, _, _)| t < previous) {
                    *hit = Some((t, normal, piece.body));
                }
            }
        });
        let first = hits[0]?.1;
        let mut sum = Vec3::ZERO;
        let mut depth = 0.0;
        let mut uniform = true;
        let mut stationary = true;
        for hit in hits {
            let (t, normal, body) = hit?;
            sum += normal;
            depth += t * self.reach;
            uniform &= normal == first;
            stationary &= step.inverse_mass(body) == 0.0;
        }
        let normal = if uniform { first } else { sum.normalize() };
        // On the slow 30-degree crossings, the suspension used the mean of the
        // five hit heights at frame start, then -n.y * dot(n.xz, travel.xz)
        // during the frame. Extrapolating each face to the root missed by 0.114 stud.
        // A character that walked off a one-stud pad came down by the same mean: its target fell 0.2 stud as each ray passed the edge,
        // and one standing with a single ray over the pad stood 0.2 stud up (Roblox 0.751 client readings of 2026-12-23: steps of
        // 0.3 to 2 studs up and down and gaps, walked at 16 and 6.4 studs/s, every printed digit).
        Some(WalkPlane { normal, origin: self.centre, height: self.centre.y - depth / 5.0, stationary, flat: uniform && first == Vec3::Y, level: false })
    }
}

/// The spatial grid level of a floor piece's filed box (world/grid.rs). Where two pieces meet a sample at the same height, the
/// one on the lower level wins: floor-coplanar-tie (Studio 0.749, two takes): a 3-stud pad flush in a 256-stud floor gave the
/// pad's FloorMaterial from PH1 in all eight lanes, whichever was made first, Part or SpawnLocation, whichever material each
/// held. A Raycast takes the first of exact ties in the same order (world/query.rs raycast, grid_order "ties").
fn tie_level(step: &Step<'_>, piece: &Collider) -> u8 {
    let (lo, hi) = step.collider_bounds(piece);
    crate::world::grid::part_level(hi - lo + Vec3::splat(2.0 * crate::world::grid::MARGIN))
}

#[doc(hidden)]
pub fn walking_friction(floor: Material) -> f32 {
    // traction-law: giving every body part friction 0.05 or 1 gave the same
    // acceleration. The moving side contributed friction 0.3 at unit weight.
    let walking = Material::from_properties([0.0, 0.3, 0.0, 1.0, 0.0, 0.0]);
    floor.combine(walking).0
}

enum FloorRay<'a> {
    Primitive(&'a Shape),
    Mesh { part: InstanceId, half: Vec3 },
}

impl<'a> FloorRay<'a> {
    fn for_piece(step: &Step<'_>, piece: &'a Collider) -> Option<(Pose, Self)> {
        match &piece.floor_geometry {
            FloorGeometry::Collider | FloorGeometry::Terrain(_) => Some((piece.pose, Self::Primitive(&piece.shape))),
            FloorGeometry::OtherMeshPiece => None,
            FloorGeometry::Mesh(mesh) => {
                // In humanoid-mesh-floor both rigs stood on the sharp sheet, 15 studs above
                // its contact core. The ray is already expressed in the part's local frame.
                Some((step.part_pose(piece.part)?, Self::Mesh { part: piece.part, half: mesh.size * 0.5 }))
            }
        }
    }

    fn cast(&self, state: &State, origin: Vec3, direction: Vec3) -> Option<(f32, Vec3)> {
        match self {
            Self::Mesh { part, half } => {
                let solid = query::Solid { part: *part, frame: Affine3A::IDENTITY, shape: query::Shape::Box(*half) };
                crate::meshes_collision::ray::intersect(state, &solid, origin, direction).map(|hit| (hit.time, hit.local_normal))
            }
            Self::Primitive(shape) => ray(shape, origin, direction),
        }
    }
}

pub(super) fn ray(shape: &Shape, origin: Vec3, direction: Vec3) -> Option<(f32, Vec3)> {
    match shape {
        Shape::Box { half } => query::ray_box(origin, direction, *half),
        Shape::Ball { r } => query::ray_sphere(origin, direction, *r),
        Shape::Cylinder { half_len, r } => query::ray_cylinder(origin, direction, *half_len, *r),
        Shape::Wedge { half } => convex::Hull::new(convex::Kind::Wedge, *half).ray(origin, direction),
        Shape::CornerWedge { half } => convex::Hull::new(convex::Kind::CornerWedge, *half).ray(origin, direction),
        Shape::Hull { hull, scale } => {
            let mut enter = f32::NEG_INFINITY;
            let mut exit = f32::INFINITY;
            let mut normal = Vec3::ZERO;
            let vertices = hull.vertices();
            for face in hull.faces().iter() {
                let &[a, b, c, ..] = face else { continue };
                let a = vertices[a as usize] * *scale;
                let b = vertices[b as usize] * *scale;
                let c = vertices[c as usize] * *scale;
                let n = (b - a).cross(c - a);
                let distance = n.dot(origin - a);
                let along = n.dot(direction);
                if along == 0.0 {
                    if distance > 0.0 { return None; }
                } else {
                    let t = -distance / along;
                    if along < 0.0 && t > enter { enter = t; normal = n; }
                    if along > 0.0 { exit = exit.min(t); }
                }
            }
            (enter > 0.0 && enter < 1.0 && enter < exit).then(|| (enter, normal.normalize_or_zero()))
        }
    }
}
