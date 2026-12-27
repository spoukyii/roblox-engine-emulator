//! A pair in one part of a crowd can change the next tick's contacts.
//! Keep gathering and integrating at the normal cadence. Between those
//! operations take only motors whose current sensor columns are clear.
use super::{Bodies, BodyId, Bounds, Frame, Rig, Walk, record_control};
use crate::world::physics::collide::Pose;
use glam::Vec3;

#[doc(hidden)]
pub use r_engine_kinds::world::physics::humanoid::walk::slice::in_kinds;
use in_kinds::Lane;

#[derive(Default)]
#[doc(hidden)]
pub struct Slices {
    #[doc(hidden)]
    pub columns: Vec<Column>,
    #[doc(hidden)]
    pub owners: Vec<bool>,
    #[doc(hidden)]
    pub lanes: Vec<Lane>,
    #[doc(hidden)]
    pub selected: Vec<(usize, Walk)>,
    #[doc(hidden)]
    pub goals: Vec<Vec3>,
    #[doc(hidden)]
    pub count: usize,
}

#[doc(hidden)]
pub struct Column {
    #[doc(hidden)]
    pub rider: Option<usize>,
    #[doc(hidden)]
    pub resting: bool,
    #[doc(hidden)]
    pub bounds: Bounds,
}

impl Column {
    #[doc(hidden)]
    pub fn obstacle(b: &Bodies, id: BodyId, frame: Frame<'_>) -> Option<Self> {
        let m = &b.meta[id];
        let pose = Pose { pos: b.pos[id], rot: b.rot_mat[id] };
        let mut bounds = Bounds::walker_column(b, id, pose)?;
        if m.prepared {
            // Same linear sweep and rotation bound as Broad::find after
            // a tick. The projection deliberately has no height limit.
            let dt = frame.dt;
            let moved = (b.velocity.linear[id] + frame.gravity * dt) * dt;
            let pad = Vec3::splat(m.radius * (b.velocity.spin[id].length() * dt).min(2.0));
            bounds.lo += moved.min(Vec3::ZERO) - pad;
            bounds.hi += moved.max(Vec3::ZERO) + pad;
            if !moved.is_finite() || !bounds.lo.is_finite() || !bounds.hi.is_finite() { return None; }
        }
        Some(Self { rider: None, resting: !m.prepared, bounds })
    }
}

impl Slices {
    #[doc(hidden)]
    pub fn floor(&self, index: usize) -> Option<BodyId> {
        // Only between selection and solve. Active IDs can visit the rigs in
        // a different order than their slots in the controller.
        if self.selected.is_empty() { return None; }
        match self.lanes[index] {
            Lane::Direct(floor) => Some(floor),
            Lane::Open(_) | Lane::Blocked => None,
        }
    }

    #[doc(hidden)]
    pub fn finish(&mut self, b: &mut Bodies, rigs: &mut [Rig], number: u64, check: bool) {
        for (index, w) in self.selected.drain(..) {
            let i = w.body;
            let r = &mut rigs[index];
            if check {
                assert_eq!(b.velocity.linear[i].to_array().map(f32::to_bits), w.linear.to_array().map(f32::to_bits), "slice linear {i} frame {number}");
                assert_eq!(b.velocity.spin[i].to_array().map(f32::to_bits), w.spin.to_array().map(f32::to_bits), "slice spin {i} frame {number}");
                assert_eq!(r.support_speed.map(f32::to_bits), Some(w.support.to_bits()));
                assert!(r.first_observation.is_none() && r.walk_plane.is_none() && r.in_range);
                assert_eq!(r.material_frame, Some(number));
                assert_eq!(r.parts_frame, Some(number));
                assert_eq!(r.feedback.ladder, w.feedback.ladder);
                assert_eq!(r.floor_part, r.sensed_floor);
                assert_eq!(r.floor_part.and_then(|p| b.slot(p)).map(|(_, id, _)| id), Some(w.floor));
                continue;
            }
            // Motors::emit includes direct riders in the support list.
            // Let record_support use the final tick, since a rider can
            // leave this floor before the frame ends.
            record_control(r, &w, number);
            b.meta[i].held = false;
            b.meta[i].constrained = true;
            b.meta[w.floor].constrained = true;
            b.velocity.linear[i] = w.linear;
            if w.width != 1 { b.correction.linear[i] += w.linear * (w.width as f32 - 1.0); }
            b.velocity.spin[i] = w.spin;
            if w.yaw.is_some() { b.meta[i].yaw_width = Some(w.width); }
        }
    }
}
