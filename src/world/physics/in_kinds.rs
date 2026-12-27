//! What the crate `kinds` has of `world::physics`, which itself is in `engine`

use super::*;
use crate::world::gravity::in_kinds::Input;
use glam::Vec3;
use std::rc::Rc;

#[derive(Default)]
#[doc(hidden)]
pub struct Parts {
    #[doc(hidden)]
    pub items: Vec<InstanceId>,
    seen: Vec<Option<InstanceId>>,
}

impl Parts {
    #[doc(hidden)]
    pub fn add(&mut self, part: InstanceId) -> bool {
        let at = part.index as usize;
        if self.seen.len() <= at { self.seen.resize(at + 1, None); }
        if self.seen[at] == Some(part) { return false; }
        self.seen[at] = Some(part);
        self.items.push(part);
        true
    }

    #[doc(hidden)]
    pub fn clear(&mut self) {
        for id in self.items.drain(..) { self.seen[id.index as usize] = None; }
    }

    #[doc(hidden)]
    pub fn contains(&self, part: InstanceId) -> bool { self.seen.get(part.index as usize) == Some(&Some(part)) }
}

// One fine tick of the physics clock (step-flight, Fixed).
#[doc(hidden)]
pub const FINE_DT: f32 = 1.0 / 240.0;

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Frame<'a> {
    #[doc(hidden)]
    pub reflection: &'a crate::Reflection,
    #[doc(hidden)]
    pub workspace: InstanceId,
    #[doc(hidden)]
    pub gravity: Vec3,
    #[doc(hidden)]
    pub stream: Option<f32>,
    #[doc(hidden)]
    pub dt: f32,
    #[doc(hidden)]
    pub fixed: bool,
    #[doc(hidden)]
    pub schedule: rows::Schedule,
    /// Air for aerodynamics, when the world has Workspace.FluidForces Experimental.
    #[doc(hidden)]
    pub air: Option<crate::world::aero::Air>,
}

/// An assembly to install: world, parts, the body to reuse, and the body a fresh one's parts came from.
#[doc(hidden)]
pub type Install = (InstanceId, Rc<[InstanceId]>, Option<body::BodyId>);


#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
#[doc(hidden)]
pub struct StepTiming {
    #[doc(hidden)]
    pub frame: u64,
    #[doc(hidden)]
    pub dt: f64,
    #[doc(hidden)]
    pub wall_ns: u64,
    #[doc(hidden)]
    pub skipped: bool,
    #[doc(hidden)]
    pub first_fine_tick: usize,
    #[doc(hidden)]
    pub last_fine_tick: usize,
}

#[doc(hidden)]
pub const PLACE_SOLVER_WARNING: &str = "Workspace.NextGenerationPhysicsSolver is Enabled in this place. r-engine does not have that solver, so the place runs on the standard one and can move differently than in Roblox.";

#[doc(hidden)]
pub fn motion_input(input: Input) -> Input {
    let finite = |v: Vec3| if v.is_finite() { v } else { Vec3::select(v.is_finite_mask(), v, Vec3::ZERO) };
    Input { linear: finite(input.linear), spin: finite(input.spin), push: finite(input.push),
        twist: finite(input.twist), blast_twist: finite(input.blast_twist), ..input }
}

#[doc(hidden)]
pub fn linear_speed_cut(edge: f32) -> f32 { 30.0 * (edge + 0.6) }

#[doc(hidden)]
pub fn box_speed_cut(half: Vec3) -> f32 { linear_speed_cut(2.0 * half.min_element()) }

#[doc(hidden)]
pub fn box_stride(speed: f32, cut: f32) -> usize {
    if speed < cut { 4 } else if speed < 3.0 * cut { 2 } else { 1 }
}

/// Methods of `FlightShape` that need what only this crate and those above it have
#[doc(hidden)]
pub trait FlightShapeInKinds: ::core::marker::Sized {
    fn from_part(shape: query::Shape, moments: impl FnOnce() -> Vec3) -> Self;
}

impl FlightShapeInKinds for FlightShape {
    fn from_part(shape: query::Shape, moments: impl FnOnce() -> Vec3) -> Self {
        match shape {
            query::Shape::Box(half) | query::Shape::Truss(half) if half.x == half.y && half.x == half.z =>
                Self::Cube { speed_cut: box_speed_cut(half), moment: moments().x },
            query::Shape::Box(half) | query::Shape::Truss(half) =>
                Self::Block { speed_cut: (2.0 * half + Vec3::splat(0.6)) * 30.0, moments: moments() },
            query::Shape::Ball(r) => Self::Ball { speed_cut: linear_speed_cut(2.0 * r), moment: moments().x },
            query::Shape::Cylinder(half, r) => Self::Block {
                speed_cut: (Vec3::new(half, r, r) * 2.0 + Vec3::splat(0.6)) * 30.0, moments: moments(),
            },
            _ => Self::Other,
        }
    }
}
