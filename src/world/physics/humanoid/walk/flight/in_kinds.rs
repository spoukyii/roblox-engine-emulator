//! What the crate `kinds` has of `world::physics::humanoid::walk::flight`, which itself is in `engine`

use super::*;
use crate::world::gravity::in_solver::FlightDrift;
use glam::Quat;
use glam::Vec3;

/// Slower riders can come to rest, and a sleeping body keeps its last flight: sleep::LINEAR is 0.325 studs/s, and half a second below
/// it comes first.
#[doc(hidden)]
pub const MOVING: f32 = 1.0;
/// The most a rider's sweep may turn in the frame, radians: Bounds::walker stops growing at 2.
#[doc(hidden)]
pub const TURN: f32 = 0.5;

#[doc(hidden)]
pub struct Waiting {
    #[doc(hidden)]
    pub id: BodyId,
    #[doc(hidden)]
    pub body: Body,
    #[doc(hidden)]
    pub intervals: [(usize, usize); 2],
}

#[doc(hidden)]
pub fn fly(input: Input, body: Body, intervals: [(usize, usize); 2], g: Vec3) -> (Motion, Vec3, Vec3) {
    let mut ticks = intervals.into_iter().flat_map(|(stride, count)| std::iter::repeat_n(stride, count));
    gravity::flight_steps::<true>(input, Some(body), (|_: Quat, _: Vec3| g, |_: Quat, _: Vec3, _: f32| None), None,
        &mut FlightDrift::default(), None, |_, _, _, _| Some((ticks.next()? as f32 / 240.0, 0.0)))
}
