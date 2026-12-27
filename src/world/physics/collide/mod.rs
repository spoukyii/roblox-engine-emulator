//! Narrowphase: contact manifolds for every ordered pair of collider shapes.
//!
//! # Changing contact rules
//! Several places restate one rule for speed. Each must give the answer of the plain code bit for bit, and
//! `differential.rs` (run by `cargo test`) compares the whole module with `reference/`, the narrowphase before these
//! fast paths, on random, drifted, adversarial and boundary inputs. When you change a rule:
//! - `reference/` is a verbatim copy of this module's arithmetic (types renamed). Apply the same change there, in the
//!   same commit, so the differential test keeps comparing like with like.
//! - `poly::Frame` stores `rot * local_normal(i)` and `rot.col(k) * half[k]` for boxes and wedges; `Placed::normal` and
//!   `Placed::vertex` read them. A change to `local_normal`, `local_vertex` or the corner numbering changes both.
//! - `contacts::Outline` memoizes `Patch::vertex`, `Patch::plane` and `Plane::flat` for one clip.
//! - `cylinder::box_face_separates` and `cylinder::cylinders_apart` return misses before `narrow`, each proven against
//!   the miss conditions of `aligned_box`, `plane`, `generators`, `cap_against_cylinder`, `inside_caps` and
//!   `support::query`. A change to any of those, or to `eps`, must keep the proof in their comments true.
//! - `support::expand_polytope` keeps `order_key(h)` beside each face for the nearest-face scan
//!   (`min_by(total_cmp)`, first minimum).
use std::sync::Arc;
use glam::{Mat3, Vec3};

#[doc(hidden)]
pub mod sphere;
mod boxes;
#[doc(hidden)]
pub mod contacts;
#[doc(hidden)]
pub mod cylinder;
#[doc(hidden)]
pub mod poly;
#[doc(hidden)]
pub mod proximity;
mod sat;
#[doc(hidden)]
pub mod support;

pub use poly::Hull;

#[derive(Clone, Debug)]
pub enum Shape {
    Ball { r: f32 },
    Box { half: Vec3 },
    Cylinder { r: f32, half_len: f32 },
    Wedge { half: Vec3 },
    CornerWedge { half: Vec3 },
    Hull { hull: Arc<Hull>, scale: Vec3 },
}

#[derive(Clone, Copy, Debug)]
pub struct Pose {
    pub pos: Vec3,
    pub rot: Mat3,
}

impl Pose {
    pub const IDENTITY: Self = Self { pos: Vec3::ZERO, rot: Mat3::IDENTITY };

    #[inline]
    pub fn compose(self, local: Self) -> Self {
        Self { pos: self.pos + self.rot * local.pos, rot: self.rot * local.rot }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct ContactPoint {
    pub pos: Vec3,
    pub depth: f32,
    pub id: u32,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Manifold {
    pub normal: Vec3,
    pub points: [ContactPoint; 4],
    pub len: u8,
}

/// Surface midpoints with positive depth for overlap. The normal points from A towards B.
#[inline]
pub fn collide(a: &Shape, pa: &Pose, b: &Shape, pb: &Pose, margin: f32, out: &mut Manifold) -> bool {
    manifold::<false>(a, pa, b, pb, margin, out)
}

/// Solver starts classify sphere tangency in the box's local frame.
/// Geometry queries measure against the world-space face.
#[doc(hidden)]
#[inline]
pub fn manifold<const START: bool>(a: &Shape, pa: &Pose, b: &Shape, pb: &Pose, margin: f32, out: &mut Manifold) -> bool {
    out.len = 0;
    match (a, b) {
        _ if !margin.is_finite() || margin < 0.0 || !contacts::valid(a, pa) || !contacts::valid(b, pb) => false,
        (Shape::Ball { r: ra }, Shape::Ball { r: rb }) => sphere::balls(pa.pos, *ra, pb.pos, *rb, margin, out),
        (Shape::Ball { r }, Shape::Box { half }) => sphere::box_manifold::<START>(pa.pos, *r, pb, *half, margin, out),
        (Shape::Box { half }, Shape::Ball { r }) => {
            let hit = sphere::box_manifold::<START>(pb.pos, *r, pa, *half, margin, out);
            if hit { out.normal = -out.normal; }
            hit
        }
        (Shape::Ball { r }, _) => cylinder::ball(*r, pa, b, pb, margin, out),
        (_, Shape::Ball { r }) => contacts::flipped(cylinder::ball(*r, pb, a, pa, margin, out), out),
        (Shape::Box { half: ha }, Shape::Box { half: hb }) => boxes::boxes(*ha, pa, *hb, pb, margin, out),
        (Shape::Cylinder { .. }, _) => cylinder::collide(a, pa, b, pb, margin, out),
        (_, Shape::Cylinder { .. }) => contacts::flipped(cylinder::collide(b, pb, a, pa, margin, out), out),
        _ => sat::collide(a, pa, b, pb, margin, out),
    }
}
