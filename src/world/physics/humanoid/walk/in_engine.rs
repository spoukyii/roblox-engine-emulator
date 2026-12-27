//! What the crate `engine` has of `world::physics::humanoid::walk`, which itself is in `motion`

use super::*;
use glam::Mat3;
use glam::Vec3;

#[derive(Default)]
#[doc(hidden)]
pub struct Batch {
    #[doc(hidden)]
    pub enabled: bool,
    #[doc(hidden)]
    pub packed: bool,
    #[doc(hidden)]
    pub per_slice: bool,
    /// Whether rigs whose parts are turned against their body's axes step with the others.
    #[doc(hidden)]
    pub turned: bool,
    #[doc(hidden)]
    pub loose: bool,
    #[doc(hidden)]
    pub mixed: mixed::Mixed,
    #[doc(hidden)]
    pub check: bool,
    #[doc(hidden)]
    pub pending: bool,
    #[doc(hidden)]
    pub ticks: tick::Ticks,
    #[doc(hidden)]
    pub slices: slice::Slices,
    #[doc(hidden)]
    pub direct_ticks: usize,
    #[doc(hidden)]
    pub full_ticks: usize,
    #[doc(hidden)]
    pub rig_ticks: usize,
    #[doc(hidden)]
    pub stats: Option<Coverage>,
    #[doc(hidden)]
    pub results: Vec<Runner>,
    #[doc(hidden)]
    pub regions: Vec<(Bounds, Reach)>,
    #[doc(hidden)]
    pub stepping: Vec<bool>,
    #[doc(hidden)]
    pub frames: usize,
    #[doc(hidden)]
    pub reads: Option<(crate::InstanceId, crate::NameId, Vec<glam::Affine3A>)>,
}

impl Batch {
    pub fn new() -> Self {
        let mode = crate::env_track::var(crate::env_track::Key::R_ENGINE_HUMANOID_WALK);
        Self {
            enabled: mode.as_deref() != Some("0"),
            check: !crate::testing::on() && mode.as_deref() == Some("check"),
            stats: (mode.as_deref() == Some("stats")).then(Coverage::default),
            mixed: mixed::Mixed::new(),
            loose: crate::env_track::var(crate::env_track::Key::R_ENGINE_WALK_LOOSE).as_deref() != Some("0"),
            turned: crate::env_track::var(crate::env_track::Key::R_ENGINE_WALK_TURNED).as_deref() != Some("0"),
            per_slice: crate::env_track::var(crate::env_track::Key::R_ENGINE_WALK_SLICES).as_deref() != Some("0"),
            packed: cfg!(target_arch = "x86_64") && crate::env_track::var(crate::env_track::Key::R_ENGINE_WALK_LANES).as_deref() != Some("0"),
            ..Self::default()
        }
    }
}

#[doc(hidden)]
pub struct Runner {
    #[doc(hidden)]
    pub index: usize,
    #[doc(hidden)]
    pub motion: Walk,
    #[doc(hidden)]
    pub drive: super::super::Drive,
    #[doc(hidden)]
    pub root: Pose,
    #[doc(hidden)]
    pub hull: Bounds,
    #[doc(hidden)]
    pub origin: Vec3,
    #[doc(hidden)]
    pub half: Vec3,
    /// The floor's turn about the vertical; none when it is square to the world.
    #[doc(hidden)]
    pub axes: Option<Mat3>,
    #[doc(hidden)]
    pub platform: usize,
    #[doc(hidden)]
    pub reach: f32,
    #[doc(hidden)]
    pub radius: f32,
    #[doc(hidden)]
    pub heading: Vec3,
    #[doc(hidden)]
    pub desired: Vec3,
    #[doc(hidden)]
    pub acceleration: f32,
    #[doc(hidden)]
    pub rising: bool,
    #[doc(hidden)]
    pub region: Bounds,
    /// The part of `region` the collision shape sweeps.
    #[doc(hidden)]
    pub swept: Bounds,
    /// Where the root's sensor stands at each tick's start.
    #[doc(hidden)]
    pub roots: Bounds,
    #[doc(hidden)]
    pub filter: Option<Filter>,
}

impl Runner {
    #[inline(always)]
    #[doc(hidden)]
    pub fn clear(&self, b: &Bodies, broad: &super::super::super::broad::Broad) -> bool {
        let w = &self.motion;
        w.rot.is_finite() && w.linear.is_finite() && w.spin.is_finite() && w.pose.pos.is_finite()
            && broad.isolated_on(b, self.region, self.platform, |piece| self.level_tile(b, piece))
    }

    /// Another floor piece the sensor may reach but never stands on this frame: a plain box no higher than this rider's floor and
    /// level with the world, square or turned about the vertical, with no listener, and under none of the root's positions. Its
    /// rays then meet it no higher than the floor the rider keeps (Footprint::sense keeps the first of equal heights), and it is no
    /// wall for the ladder probe (`R_ENGINE_WALK_TILES=0`: no other piece in reach).
    fn level_tile(&self, b: &Bodies, piece: &physics::body::Collider) -> bool {
        if !tiles() { return false; }
        let Shape::Box { half } = &piece.shape else { return false };
        let under = Bounds::of_collider(piece);
        let floor = self.origin.y + self.half.y;
        let top = piece.pose.pos.y + half.y;
        // (the rider stands on the mean of its five walk rays, which a lower box under any of them brings down)
        let rays = if top < floor { 0.8 * self.drive.size.z } else { 0.0 };
        let (lo, hi) = (self.roots.lo - rays, self.roots.hi + rays);
        b.meta[piece.body].anchored && piece.pose.rot.y_axis == Vec3::Y && top <= floor && !piece.interested
            && matches!(piece.floor_geometry, FloorGeometry::Collider)
            && (under.hi.x < lo.x || hi.x < under.lo.x || under.hi.z < lo.z || hi.z < under.lo.z)
    }

    #[doc(hidden)]
    pub fn reach(&self) -> Reach { Reach { region: self.region, body: self.swept, filter: self.filter } }

    /// Whether a part of this rider or its floor listens for touches or can be touched by a listener: the only pairs that could
    /// touch while its region holds nothing else.
    #[doc(hidden)]
    pub fn touches(&self, b: &Bodies) -> bool {
        b.shapes[b.meta[self.motion.body].shapes.clone()].iter().any(|piece| piece.interested) || b.shapes[self.platform].interested
    }

    /// `p` in the floor's axes, as Footprint::sense works it out: the offset turned back, or the offset alone on a square floor.
    #[inline]
    #[doc(hidden)]
    pub fn floor_local(&self, p: Vec3) -> Vec3 {
        match self.axes { None => p - self.origin, Some(rot) => rot.transpose() * (p - self.origin) }
    }
}

#[doc(hidden)]
pub fn record_control(r: &mut Rig, w: &Walk, number: u64) {
    r.relative = w.relative;
    r.turning = w.turning;
    r.feedback = w.feedback;
    r.support_speed = Some(w.support);
    r.material_frame = Some(number);
    r.parts_frame = Some(number);
    r.walk_plane = None;
    r.touchdown_brake = false;
    r.impulse_lift = None;
    r.floor_offset = w.offset;
    r.first_observation = None;
}
