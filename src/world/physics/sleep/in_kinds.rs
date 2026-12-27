//! What the crate `kinds` has of `world::physics::sleep`, which itself is in `engine`

use super::*;

// Creator Hub, Physics / Sleep system. Angular thresholds measure rim speed in studs/s.
// Studio 0.747 sleep-speeds, a two-stud block on a frictionless plane: 0.32 stops, 0.329 keeps moving.
#[doc(hidden)]
pub const LINEAR: f32 = 0.325;
#[doc(hidden)]
pub const RIM: f32 = 0.42;
// Studio 0.747 sleep-speeds: the supported ball threshold uses the contact radius.
#[doc(hidden)]
pub const BALL_RIM: f32 = 0.25;
#[doc(hidden)]
pub const ACCELERATION: f32 = 0.24;
// Both 0.747 sleep-speeds server takes stopped the slow boxes on frame 110 after the write on 80.
// Their PostSimulation clocks accumulated 124 fine ticks; the translating control ran on its own clock.
#[doc(hidden)]
pub const CONTACT_QUIET_TIME: f32 = 124.0 / 240.0;
// The unsupported launch and resting hinge/rope controls slept after 32 nominal frames.
#[doc(hidden)]
pub const FREE_QUIET_TIME: f32 = 127.0 / 240.0;
#[doc(hidden)]
pub const NONE: usize = usize::MAX;

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Support {
    #[doc(hidden)]
    pub first: BodyId,
    #[doc(hidden)]
    pub floor: BodyId,
    #[doc(hidden)]
    pub previous: BodyId,
    #[doc(hidden)]
    pub next: BodyId,
}

impl Support {
    #[doc(hidden)]
    pub const EMPTY: Self = Self { first: NONE, floor: NONE, previous: NONE, next: NONE };
}
