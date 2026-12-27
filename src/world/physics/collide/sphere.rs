use glam::Vec3;
use super::{ContactPoint, Manifold, Pose};

fn point(out: &mut Manifold, normal: Vec3, pos: Vec3, depth: f32, id: u32) -> bool {
    out.normal = normal;
    out.points[0] = ContactPoint { pos, depth, id };
    out.len = 1;
    true
}

pub(super) fn balls(a: Vec3, ra: f32, b: Vec3, rb: f32, margin: f32, out: &mut Manifold) -> bool {
    let delta = b - a;
    let distance = delta.length();
    let depth = ra + rb - distance;
    if depth < -margin { return false; }
    let normal = if distance > 0.0 { delta / distance } else { Vec3::X };
    point(out, normal, a + normal * (ra - depth * 0.5), depth, 0)
}

/// Signed distance to the nearest surface. Inside, the closest face
/// determines the escape direction just as in the manifold below.
#[doc(hidden)]
pub fn box_distance(centre: Vec3, box_pose: &Pose, half: Vec3) -> f32 {
    let gaps = (box_pose.rot.transpose() * (centre - box_pose.pos)).abs() - half;
    if gaps.cmpgt(Vec3::ZERO).bitmask().count_ones() <= 1 { gaps.max_element() }
    else { gaps.max(Vec3::ZERO).length() }
}

#[doc(hidden)]
pub fn ball_box(centre: Vec3, r: f32, box_pose: &Pose, half: Vec3, margin: f32, out: &mut Manifold) -> bool {
    box_manifold::<false>(centre, r, box_pose, half, margin, out)
}

pub(super) fn box_manifold<const START: bool>(centre: Vec3, r: f32, box_pose: &Pose, half: Vec3, margin: f32, out: &mut Manifold) -> bool {
    let local = box_pose.rot.transpose() * (centre - box_pose.pos);
    let gaps = local.abs() - half;
    if gaps.cmpgt(Vec3::ZERO).bitmask().count_ones() <= 1 {
        let axis = if gaps.x >= gaps.y && gaps.x >= gaps.z { 0 } else if gaps.y >= gaps.z { 1 } else { 2 };
        let positive = local[axis] >= 0.0;
        let outward = box_pose.rot.col(axis) * if positive { 1.0 } else { -1.0 };
        // Measuring from the world face preserves the sphere's low bits on a thick slab.
        // Studio 0.747 overlap keeps them while correcting a 0.25-stud initial penetration.
        let plane = box_pose.pos + outward * half[axis];
        let depth = r - (centre - plane).dot(outward);
        let depth = if START {
            // A centre one ulp above the world face can still be at
            // exactly one radius in box space (one-stud-boundary).
            if gaps[axis] > r + margin { return false; }
            depth.max(-margin)
        } else {
            if depth < -margin { return false; }
            depth
        };
        let feature = [1, 3, 9][axis] * if positive { 2 } else { 1 };
        return point(out, -outward, centre - outward * (r - depth * 0.5), depth, feature);
    }
    let delta = local.clamp(-half, half) - local;
    let distance = delta.length();
    let depth = r - distance;
    if depth < -margin { return false; }
    let normal = box_pose.rot * (delta / distance);
    let feature = |axis: usize| if local[axis] < -half[axis] { 1 } else if local[axis] > half[axis] { 2 } else { 0 };
    point(out, normal, centre + normal * (r - depth * 0.5), depth, feature(0) + 3 * feature(1) + 9 * feature(2))
}
