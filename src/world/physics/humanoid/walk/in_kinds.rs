//! What the crate `kinds` has of `world::physics::humanoid::walk`, which itself is in `motion`

use super::*;
use crate::world::physics::humanoid::in_kinds::Feedback;
use glam::Quat;
use glam::Vec3;

// The two frame counts can overlap when a coarse drive takes the first
// slice. The two tick counts are disjoint. Both denominators include idle rigs.
#[derive(Default)]
#[doc(hidden)]
pub struct Coverage {
    #[doc(hidden)]
    pub frames: usize,
    #[doc(hidden)]
    pub whole: usize,
    #[doc(hidden)]
    pub tails: usize,
    #[doc(hidden)]
    pub direct: usize,
    #[doc(hidden)]
    pub observations: usize,
    #[doc(hidden)]
    pub seen: Vec<bool>,
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Walk {
    #[doc(hidden)]
    pub body: BodyId,
    #[doc(hidden)]
    pub floor: BodyId,
    #[doc(hidden)]
    pub pose: Pose,
    #[doc(hidden)]
    pub rot: Quat,
    #[doc(hidden)]
    pub linear: Vec3,
    #[doc(hidden)]
    pub spin: Vec3,
    #[doc(hidden)]
    pub turning: motion::Turning,
    #[doc(hidden)]
    pub feedback: Feedback,
    #[doc(hidden)]
    pub relative: Vec3,
    #[doc(hidden)]
    pub support: f32,
    #[doc(hidden)]
    pub width: usize,
    #[doc(hidden)]
    pub yaw: Option<f32>,
    #[doc(hidden)]
    pub offset: Vec3,
}

/// What a body can meet: one of its collidable pieces, where all of them are in one collision group, and its floor sensor (none
/// for a body that is not a rig).
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Filter { #[doc(hidden)] pub piece: usize, #[doc(hidden)] pub sensor: Option<floor::Sensor> }

impl Filter {
    /// None, which meets everything: the pieces differ, or `R_ENGINE_WALK_GROUPS=0`.
    #[doc(hidden)]
    pub fn of(b: &Bodies, i: BodyId, sensor: Option<floor::Sensor>) -> Option<Self> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_GROUPS, &ON, |v| v != Some("0")) { return None; }
        let mut pieces = b.meta[i].shapes.clone().filter(|&s| b.shapes[s].collidable);
        let piece = pieces.next()?;
        let kind = |s: usize| (b.shapes[s].group, b.shapes[s].mask);
        pieces.all(|s| kind(s) == kind(piece)).then_some(Self { piece, sensor })
    }

    /// Two bodies that can pass through each other, neither of which the other's sensor can find.
    fn apart(b: &Bodies, first: Option<Self>, second: Option<Self>) -> bool {
        let (Some(x), Some(y)) = (first, second) else { return false };
        let (p, q) = (&b.shapes[x.piece], &b.shapes[y.piece]);
        let finds = |sensor: Option<floor::Sensor>, piece| sensor.is_some_and(|s| s.allows(piece));
        !p.allows(q) && !finds(x.sensor, q) && !finds(y.sensor, p)
    }
}

/// What two walkers' regions may share: their sensors' reaches, so long as neither reaches the other's body
/// (`R_ENGINE_WALK_REACH=0`: no overlap at all). `body`: where the walker's collision shape sweeps this frame.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Reach { #[doc(hidden)] pub region: Bounds, #[doc(hidden)] pub body: Bounds, #[doc(hidden)] pub filter: Option<Filter> }

impl Reach {
    #[doc(hidden)]
    pub fn apart(b: &Bodies, x: &Self, y: &Self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let reach = crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_REACH, &ON, |v| v != Some("0"));
        Filter::apart(b, x.filter, y.filter) || reach && !x.region.meets(y.body) && !y.region.meets(x.body)
    }

    /// The same in the horizontal plane only, for the mixed path's columns.
    #[doc(hidden)]
    pub fn columns_apart(b: &Bodies, x: &Self, y: &Self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let reach = crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_REACH, &ON, |v| v != Some("0"));
        let meets = |p: Bounds, q: Bounds| p.lo.x <= q.hi.x && q.lo.x <= p.hi.x && p.lo.z <= q.hi.z && q.lo.z <= p.hi.z;
        Filter::apart(b, x.filter, y.filter) || reach && !meets(x.region, y.body) && !meets(y.region, x.body)
    }
}

// Every yaw of the five floor rays and the forward ladder probe of Rig::observe.
#[doc(hidden)]
pub fn tiles() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_TILES, &ON, |v| v != Some("0"))
}
