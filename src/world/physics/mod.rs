//! Rigid assemblies, integrated after PreSimulation. Geometry and script writes enter the solver at frame boundaries.
#[doc(hidden)]
pub mod aero_names;
#[doc(hidden)]
pub mod body {
    pub use r_engine_solver::world::physics::body::*;
    #[doc(hidden)]
    pub mod in_engine;
    pub use crate::world::physics::body::in_engine::{MeshFloorInEngine, BodiesInEngine};
}
#[doc(hidden)]
pub mod broad;
pub use r_engine_solver::world::physics::collide;
#[doc(hidden)]
pub mod constraints {
    #[doc(hidden)]
    pub mod animation;
    pub mod articulated;
    #[doc(hidden)]
    pub mod ball_socket;
    #[doc(hidden)]
    pub mod cylindrical;
    #[doc(hidden)]
    pub mod distance;
    #[doc(hidden)]
    pub mod drive;
    #[doc(hidden)]
    pub mod geometry;
    #[doc(hidden)]
    pub mod hinge;
    #[doc(hidden)]
    pub mod inputs;
    pub use r_engine_solver::world::physics::constraints::pivot_pairs;
    #[doc(hidden)]
    pub mod prismatic;
    #[doc(hidden)]
    pub mod torsion;
    #[doc(hidden)]
    pub mod universal;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::constraints::drive::{Coordinate, Limits};
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::constraints::drive::in_solver::Drive;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::constraints::inputs::{Inputs, Keys};
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::constraints::geometry::Pair;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::constraints::pivot_pairs::PivotPairs;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::constraints::geometry::in_solver::{Rows, Warm, angle, cross_axis, position};
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::constraints::distance::Winches;
}
#[doc(hidden)]
pub use r_engine_solver::world::physics::contact;
#[doc(hidden)]
pub mod controllers {
    #[doc(hidden)]
    pub mod in_engine;
    pub use r_engine_kinds::world::physics::controllers::in_kinds;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::body::BodyId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::reflection::{ClassId, NameId};
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::dom::in_base::InstanceId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::controllers::in_kinds::{Kind, Turn};
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::controllers::in_engine::Shared;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::rows::in_engine::Step;
    #[allow(unused_imports)]
    pub(crate) use crate::world::part_sensor;
}
#[doc(hidden)]
pub mod endpoint {
    pub use r_engine_solver::world::physics::endpoint::*;
    #[doc(hidden)]
    pub mod in_engine;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::dom::in_base::InstanceId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::collide::Pose;
}
#[doc(hidden)]
pub mod events {
    #[doc(hidden)]
    pub mod in_engine;
    pub use r_engine_kinds::world::physics::events::in_kinds;
    pub mod reports {
        #[doc(hidden)]
        pub mod in_engine;
        pub use r_engine_kinds::world::physics::events::reports::in_kinds;
        #[allow(unused_imports)]
        pub(crate) use r_engine_base::dom::in_base::InstanceId;
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::events::in_kinds::PartPair;
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::events::reports::in_kinds::Reports;
        #[allow(unused_imports)]
        pub(crate) use crate::in_engine::State;
        #[allow(unused_imports)]
        pub(crate) use crate::world::physics::events::reports::in_engine::{fire, reporting};
    }
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::events::in_kinds::{BlastNames, PartPair, TouchNames, TouchPairs, TouchSample, limb_owners, ordered};
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::events::in_engine::{Events, Exclusions, signal_created};
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::dom::in_base::InstanceId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::collide::Manifold;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::reflection::Reflection;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::signal::in_base::SignalId;
    #[allow(unused_imports)]
    pub(crate) use crate::in_engine::State;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::collide;
    #[allow(unused_imports)]
    pub(crate) use crate::world::joints;
}
#[doc(hidden)]
pub mod humanoid {
    pub mod activity;
    pub mod climb {
        pub use r_engine_kinds::world::physics::humanoid::climb::in_kinds;
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::humanoid::climb::in_kinds::Ladder;
    }
    pub mod floor {
        #[doc(hidden)]
        pub mod in_engine;
        pub use r_engine_kinds::world::physics::humanoid::floor::in_kinds;
        #[allow(unused_imports)]
        pub(crate) use r_engine_solver::world::physics::body::Collider;
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::humanoid::floor::in_kinds::{Observation, Sensor, WalkPlane};
        #[allow(unused_imports)]
        pub(crate) use crate::in_engine::State;
    }
    #[doc(hidden)]
    pub mod in_engine;
    pub use r_engine_kinds::world::physics::humanoid::in_kinds;
    pub use r_engine_kinds::world::physics::humanoid::motion;
    pub mod scale {
        pub use r_engine_kinds::world::physics::humanoid::scale::in_kinds;
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::humanoid::scale::in_kinds::Changes;
    }
    pub mod seat {
        pub use r_engine_kinds::world::physics::humanoid::seat::in_kinds;
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::humanoid::seat::in_kinds::Seats;
    }
    pub use r_engine_kinds::world::physics::humanoid::steady;
    pub mod translation;
    pub mod walk {
        pub mod flight;
        #[doc(hidden)]
        pub mod in_engine;
        pub use r_engine_kinds::world::physics::humanoid::walk::in_kinds;
        pub mod mixed {
            #[doc(hidden)]
            pub mod in_engine;
            pub use r_engine_kinds::world::physics::humanoid::walk::mixed::in_kinds;
            #[allow(unused_imports)]
            pub(crate) use r_engine_solver::world::physics::body::Bodies;
            #[allow(unused_imports)]
            pub(crate) use r_engine_solver::world::physics::broad::in_solver::Bounds;
            #[allow(unused_imports)]
            pub(crate) use r_engine_kinds::world::physics::humanoid::walk::in_kinds::{Filter, Reach};
            #[allow(unused_imports)]
            pub(crate) use r_engine_kinds::world::physics::in_kinds::Frame;
            #[allow(unused_imports)]
            pub(crate) use crate::world::physics::humanoid::walk::mixed::in_engine::Mixed;
            #[allow(unused_imports)]
            pub(crate) use r_engine_solver::world::physics::collide::Pose;
            #[allow(unused_imports)]
            pub(crate) use r_engine_kinds::world::physics::humanoid::walk::mixed::in_kinds::Region;
        }
        pub mod slice;
        pub use r_engine_kinds::world::physics::humanoid::walk::tick;
        #[allow(unused_imports)]
        pub(crate) use crate::world::physics::humanoid::walk::in_engine::{Batch, Runner, record_control};
        #[allow(unused_imports)]
        pub(crate) use r_engine_solver::world::physics::body::{Bodies, BodyId, FloorGeometry};
        #[allow(unused_imports)]
        pub(crate) use r_engine_solver::world::physics::broad::in_solver::Bounds;
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::humanoid::walk::in_kinds::{Coverage, Filter, Reach, Walk, tiles};
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::physics::in_kinds::Frame;
        #[allow(unused_imports)]
        pub(crate) use r_engine_solver::world::physics::collide::{Pose, Shape};
        #[allow(unused_imports)]
        pub(crate) use r_engine_kinds::world::humanoid::in_kinds::RUNNING;
        #[allow(unused_imports)]
        pub(crate) use crate::world::physics::humanoid::in_engine::Rig;
        #[allow(unused_imports)]
        pub(crate) use crate::world::physics::humanoid::floor;
        #[allow(unused_imports)]
        pub(crate) use crate::world::physics;
    }
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::body::BodyId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::humanoid::in_kinds::{CLIMBING, JUMPING, RUNNING};
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::humanoid::in_engine::{Controllers, Handle, Rig};
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::humanoid::in_kinds::{Drive, Feedback, Names, WalkInput};
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::reflection::EnumItemId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::dom::in_base::InstanceId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::collide::Pose;
    #[allow(unused_imports)]
    pub(crate) use crate::world::humanoid::in_engine::SWIMMING;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::humanoid::floor::in_kinds::{Sensor, Surface};
    #[allow(unused_imports)]
    pub(crate) use crate::in_engine::State;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::rows::in_engine::Step;
    #[allow(unused_imports)]
    pub(crate) use crate::world::frame;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::rows;
}
#[doc(hidden)]
pub use r_engine_solver::world::physics::island;
#[doc(hidden)]
pub use r_engine_solver::world::physics::ldl;
#[doc(hidden)]
pub mod movers;
#[doc(hidden)]
pub use r_engine_solver::world::physics::parallel;
pub use parallel::{JobThreads, enter_job, set_job_tokens};
#[doc(hidden)]
pub use r_engine_solver::world::physics::rate;
pub mod rows {
    pub use r_engine_solver::world::physics::rows::*;
    #[doc(hidden)]
    pub mod in_engine;
    pub use crate::world::physics::rows::in_engine::{Step, Source, register, retain_endpoint, retained_parts_at_root, release_endpoint, wake};
    #[doc(hidden)]
    pub use crate::world::physics::rows::in_engine::Sources;
    #[allow(unused_imports)]
    pub(crate) use r_engine_solver::world::physics::body::Bodies;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::dom::in_base::InstanceId;
}
#[doc(hidden)]
pub mod skateboard {
    pub use r_engine_solver::world::physics::skateboard::*;
    #[doc(hidden)]
    pub mod in_engine;
    pub use r_engine_kinds::world::physics::skateboard::in_kinds;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::skateboard::in_kinds::STEER_START;
    pub use r_engine_kinds::world::physics::skateboard::in_kinds::Names;
    pub use crate::world::physics::skateboard::in_engine::BoardInEngine;
}
#[doc(hidden)]
pub mod sleep;
#[doc(hidden)]
pub use r_engine_solver::world::physics::solver;
#[doc(hidden)]
pub mod fallen;
#[doc(hidden)]
pub use r_engine_solver::world::physics::stiffness;
#[doc(hidden)]
pub mod summaries {
    #[doc(hidden)]
    pub mod in_engine;
    pub use r_engine_kinds::world::physics::summaries::in_kinds;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::dom::in_base::InstanceId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::signal::in_base::SignalId;
    #[allow(unused_imports)]
    pub(crate) use crate::world::physics::summaries::in_engine::Summaries;
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::physics::summaries::in_kinds::{Summary, patch_area};
}
#[doc(hidden)]
pub mod terrain;

use std::rc::Rc;
use glam::Vec3;
use crate::{ClassId, Engine, InstanceId, NameId, State};
use super::{gravity, joints, query};
use body::Bodies;
use broad::Broad;
use contact::Contacts;
use island::Islands;
use sleep::Sleep;
use solver::Solver;

#[doc(hidden)]
pub use r_engine_solver::world::physics::in_solver;
#[doc(hidden)]
pub use r_engine_kinds::world::physics::in_kinds;
use in_solver::cube_stride;
#[doc(hidden)]
pub use in_solver::{FlightShape, Substep};
use in_kinds::{Install, Parts, box_stride, linear_speed_cut, motion_input};
#[doc(hidden)]
pub use in_kinds::{FINE_DT, Frame, PLACE_SOLVER_WARNING, StepTiming};

/// Which parts have a place in a body. Every way in asks here (the first walk, a later edit, an assembly's members), so the Terrain
/// never gets one: its Size is the box its cells may fill, not a shape. A part joined to it is still held, as the rest of an assembly
/// whose anchored root has no shape (`assemble`, `endpoint_binding`).
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Participation {
    #[doc(hidden)]
    pub terrain: ClassId,
    #[doc(hidden)]
    pub anchored: NameId,
    #[doc(hidden)]
    pub collide: NameId,
    #[doc(hidden)]
    pub touch: NameId,
    #[doc(hidden)]
    pub query: NameId,
}

impl Participation {
    #[doc(hidden)]
    pub fn enabled(self, dom: &crate::dom::Dom, part: InstanceId) -> bool {
        let obj = dom.at(part);
        obj.class != self.terrain && [self.collide, self.touch, self.query].into_iter().any(|key| {
            dom.raw_get_of(obj, key).and_then(crate::value::Value::as_bool) != Some(false)
        })
    }

    #[doc(hidden)]
    pub fn enters(self, state: &mut State, reflection: &crate::reflection::Reflection, part: InstanceId) -> bool {
        self.enabled(&state.dom, part) || state.dom.at(part).class != self.terrain && state.dom.boolean(part, self.anchored) != Some(true)
            && joints::grid_root(state, reflection, part) == part
    }

    #[doc(hidden)]
    pub fn member(self, dom: &crate::dom::Dom, part: InstanceId, root: InstanceId, anchored: bool) -> bool {
        part == root && !anchored && dom.at(part).class != self.terrain || self.enabled(dom, part)
    }
}

#[doc(hidden)]
pub struct Names {
    #[doc(hidden)]
    pub shape: query::ShapeNames,
    #[doc(hidden)]
    pub world_root: ClassId,
    #[doc(hidden)]
    pub part: ClassId,
    #[doc(hidden)]
    pub participation: Participation,
    #[doc(hidden)]
    pub group: NameId,
    #[doc(hidden)]
    pub gravity: NameId,
    #[doc(hidden)]
    pub fixed: Option<(NameId, crate::reflection::EnumItemId)>,
    #[doc(hidden)]
    pub fluid: aero_names::Fluid,
    #[doc(hidden)]
    pub spring: Option<ClassId>,
    #[doc(hidden)]
    pub pivots: [Option<ClassId>; 3],
    #[doc(hidden)]
    pub prismatic: Option<ClassId>,
    #[doc(hidden)]
    pub torsion: Option<ClassId>,
    #[doc(hidden)]
    pub humanoid: Option<ClassId>,
    #[doc(hidden)]
    pub align_position: Option<(ClassId, NameId)>,
    #[doc(hidden)]
    pub linear_velocity: Option<ClassId>,
    #[doc(hidden)]
    pub skateboard: Option<skateboard::Names>,
}

#[doc(hidden)]
pub struct Physics {
    #[doc(hidden)]
    pub names: Names,
    #[doc(hidden)]
    pub dirty: bool,
    #[doc(hidden)]
    pub masks_changed: bool,
    #[doc(hidden)]
    pub written_groups: u32,
    #[doc(hidden)]
    pub exclusions_changed: bool,
    #[doc(hidden)]
    pub pending: Parts,
    /// Roots whose network owner changed since the last topology pass (they are in `pending` too).
    #[doc(hidden)]
    pub handed: Parts,
    #[doc(hidden)]
    pub candidates: Parts,
    #[doc(hidden)]
    pub conveyors: Parts,
    #[doc(hidden)]
    pub reanchored: Parts,
    #[doc(hidden)]
    pub roots: Parts,
    #[doc(hidden)]
    pub retiring: Vec<body::BodyId>,
    #[doc(hidden)]
    pub departing: Vec<InstanceId>,
    #[doc(hidden)]
    pub reserved: Vec<bool>,
    /// Assemblies to install.
    #[doc(hidden)]
    pub next: Vec<Install>,
    #[doc(hidden)]
    pub pieces: body::Pieces,
    #[doc(hidden)]
    pub members: Vec<InstanceId>,
    #[doc(hidden)]
    pub hierarchy_scratch: Vec<InstanceId>,
    #[doc(hidden)]
    pub flights: humanoid::walk::flight::Flights,
    /// Where the parts a script placed since the last frame were before it (none but on a frame of motion edits).
    #[doc(hidden)]
    pub placed: Vec<broad::Bounds>,
    #[doc(hidden)]
    pub reframed: Vec<body::BodyId>,
    #[doc(hidden)]
    pub prepared: usize,
    #[doc(hidden)]
    pub driven_bodies: Vec<body::BodyId>,
    #[doc(hidden)]
    pub awake_parts: usize,
    #[doc(hidden)]
    pub gravity: f32,
    #[doc(hidden)]
    pub clock: rows::FineClock,
    #[doc(hidden)]
    pub bodies: Bodies,
    /// Aerodynamic surface per body id (world/aero.rs), when the world has Workspace.FluidForces Experimental. Engine
    /// side, beside the body store: only free flight (world::gravity) reads it. Every install writes its entry.
    #[doc(hidden)]
    pub aero: Vec<Option<Rc<crate::world::aero::AeroBody>>>,
    #[doc(hidden)]
    pub broad: Broad,
    #[doc(hidden)]
    pub samples: rate::Samples,
    #[doc(hidden)]
    pub sleep: Sleep,
    #[doc(hidden)]
    pub sleep_changed: bool,
    #[doc(hidden)]
    pub islands: Islands,
    #[doc(hidden)]
    pub contacts: Contacts,
    #[doc(hidden)]
    pub events: events::Events,
    /// BindToCollisionSummaries' subscriptions and the frame's patches (summaries.rs)
    #[doc(hidden)]
    pub summaries: summaries::Summaries,
    #[doc(hidden)]
    pub solver: Solver,
    #[doc(hidden)]
    pub fallen: fallen::FallenParts,
    #[doc(hidden)]
    pub sources: rows::Sources,
    #[doc(hidden)]
    pub foci: Vec<gravity::Focus>,
    #[doc(hidden)]
    pub spheres: Vec<(Vec3, f32)>,
    #[doc(hidden)]
    pub mass_parts: gravity::MassParts,
    /// Whether an assembly integrates with the welded mass a script reads as AssemblyMass (`joints::solver_mass`). Studio 0.747 measure-humanoid/dead-passive-feet: a jointed rig held up by a VectorForce of
    /// Gravity * AssemblyMass keeps a vertical velocity of exactly 0. Kill switch: R_ENGINE_LEGACY_WELDED_MASS=0.
    #[doc(hidden)]
    pub legacy_welded_mass: bool,
    /// Whether the place asks for a solver r-engine doesn't have ([`warn_place_solver`])
    #[doc(hidden)]
    pub other_solver: bool,
    #[doc(hidden)]
    pub controllers: Option<controllers::Shared>,
    #[doc(hidden)]
    pub winches: Option<constraints::Winches>,
    /// The Terrain's surface near what moves (terrain.rs)
    #[doc(hidden)]
    pub terrain: terrain::Ground,
    #[doc(hidden)]
    pub timings: Option<Vec<StepTiming>>,
}

/// Tells the run's Output that the place asks for a solver r-engine doesn't have (`Workspace.NextGenerationPhysicsSolver`
/// saved as Enabled). Such a place steps with the standard solver. A loopback run's server says it for its clients.
pub(crate) fn warn_place_solver(engine: &Engine) {
    if engine.loopback.borrow().as_ref().is_some_and(|end| matches!(end.side, crate::loopback::Side::Client)) { return; }
    if let Some(scene) = &mut engine.state.borrow_mut().physics { scene.other_solver = true; }
    engine.warn(PLACE_SOLVER_WARNING);
}

impl Physics {
    #[doc(hidden)]
    pub fn withdraw_published(&mut self, body: body::BodyId) {
        self.bodies.meta[body].publish_awake(&mut self.awake_parts, 0);
    }

    #[doc(hidden)]
    pub fn clock_summary(&self, state: &State, workspace: InstanceId) -> serde_json::Value {
        let fixed = self.fixed(state, workspace);
        let phase_source = if self.clock.phase_override.is_some() { "override" } else if self.clock.measured_birth.is_some() { "birthTicks" } else { "default" };
        serde_json::json!({ "method": if fixed { "Fixed" } else { "Adaptive" },
            "birthTicks": if fixed { Some(4) } else { self.clock.measured_birth },
            "source": if fixed { "fixed" } else if self.clock.measured_birth.is_some() { "override" } else { "default" },
            "phaseVersion": 2, "worldPhase": self.clock.origin, "phaseSource": phase_source,
            "solver": "legacy",
            "firstFrameFineTicks": self.clock.first_slots })
    }

    #[doc(hidden)]
    pub fn fixed(&self, state: &State, workspace: InstanceId) -> bool {
        self.names.fixed.is_some_and(|(name, fixed)| state.dom.raw_get(workspace, name).and_then(crate::value::Value::as_enum) == Some(fixed))
    }

    #[doc(hidden)]
    pub fn timing_summary(&self) -> Option<serde_json::Value> {
        let steps = self.timings.as_ref()?;
        Some(serde_json::json!({ "steps": steps.len(), "skippedSteps": steps.iter().filter(|s| s.skipped).count(),
            "simulatedSeconds": steps.iter().map(|s| s.dt).sum::<f64>(),
            "wallNs": steps.iter().map(|s| s.wall_ns).sum::<u64>(), "frames": steps }))
    }

    #[doc(hidden)]
    pub fn pivot_holds_apart(&self, a: InstanceId, b: InstanceId) -> bool { self.broad.pivots.contains(a, b) }

    #[doc(hidden)]
    pub fn mask_written(&mut self, groups: u32, affects: impl Fn(InstanceId, InstanceId) -> bool) {
        self.written_groups |= groups;
        self.broad.wake.clear();
        self.events.mask_written(&self.bodies, affects, &mut self.broad.wake);
        for &id in &self.broad.wake {
            if !self.sleep.sleeping(id) { continue; }
            self.sleep_changed |= self.sleep.wake(&mut self.bodies, id, &mut self.events);
        }
    }

    #[doc(hidden)]
    pub fn geometry_changed(&mut self) { self.masks_changed = true; }

    #[doc(hidden)]
    #[inline]
    pub fn note_pose(&mut self, id: body::BodyId) {
        if !self.bodies.meta[id].reframe {
            self.bodies.meta[id].reframe = true;
            self.reframed.push(id);
        }
    }

    #[doc(hidden)]
    pub fn untracked_visual(&self, dom: &crate::dom::Dom, part: InstanceId) -> bool {
        self.bodies.find(part).is_none() && !self.names.participation.enabled(dom, part)
    }

    /// Whether this side has stepped the assembly at `root` as a free body.
    #[doc(hidden)]
    pub fn stepped(&self, root: InstanceId) -> bool {
        self.bodies.find(root).is_some_and(|id| self.bodies.inv_mass[id] > 0.0 && !self.bodies.meta[id].first)
    }

    /// The assemblies in `world`: each root and its centre of mass, anchored ones and the ones another side steps (installed
    /// fixed) included (automatic ownership by distance, world/ownership.rs).
    #[doc(hidden)]
    pub fn assembly_roots(&self, world: InstanceId) -> impl Iterator<Item = (InstanceId, Vec3)> + '_ {
        let bodies = &self.bodies;
        bodies.meta.iter().enumerate().filter(move |&(_, m)| m.valid && m.world == world && bodies.find(m.root).is_some()).map(|(id, m)| (m.root, bodies.pos[id]))
    }

    #[doc(hidden)]
    pub fn ownership_changed(&mut self, root: InstanceId) {
        self.pending.add(root);
        self.handed.add(root);
    }

    #[doc(hidden)]
    pub fn motion_changed(&mut self, part: InstanceId) {
        self.bodies.endpoints.mark(part);
        self.bodies.endpoints.mark_root(part);
        if let Some(id) = self.bodies.find(part) { self.refresh_motion(id); }
    }

    #[doc(hidden)]
    pub fn refresh_motion(&mut self, id: body::BodyId) {
        if self.bodies.inv_mass[id] == 0.0 {
            self.note_pose(id);
        } else {
            self.bodies.meta[id].refresh = true;
            self.sleep_changed |= self.sleep.wake(&mut self.bodies, id, &mut self.events);
        }
    }

    #[doc(hidden)]
    pub fn conveyor_changed(&mut self, root: InstanceId) { self.conveyors.add(root); }

    #[doc(hidden)]
    pub fn keep_conveyor_motion(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup) {
        for &root in &self.conveyors.items {
            if state.dom.get(root).is_none() || state.dom.boolean(root, self.names.participation.anchored) != Some(true)
                || super::world_root_of(state, &engine.reflection, self.names.world_root, root) != Some(engine.world().workspace) { continue; }
            let parts = joints::assembly_parts(state, &engine.reflection, root);
            if let Some((&first, followers)) = parts.split_first() && first == root && !followers.is_empty() {
                gravity::hold(state, setup, root, followers);
            }
        }
        self.conveyors.clear();
    }

    #[doc(hidden)]
    pub fn has_work(&self) -> bool {
        !self.conveyors.items.is_empty() || self.dirty || self.masks_changed || self.exclusions_changed || !self.events.changed_parts.is_empty()
            || !self.pending.items.is_empty() || !self.reframed.is_empty() || !self.fallen.invalid_mass.items.is_empty()
            || !self.bodies.awake.is_empty() || !self.bodies.changes.is_empty() || self.sources.pending()
            || !self.bodies.endpoints.pending.is_empty() || !self.bodies.endpoints.changed.is_empty() || self.broad.pivots.has_changes()
    }

    #[doc(hidden)]
    pub fn row_endpoints(&mut self) -> bool {
        let b = &mut self.bodies;
        let mut woke = false;
        self.sources.point_starts.clear();
        let rows = self.sources.rows.iter().enumerate().map(|(index, row)| {
            if row.pivot_start { self.sources.point_starts.push(index); }
            row.bodies
        });
        for [a, c] in self.sources.connections.iter().map(|c| c.bodies).chain(rows) {
            if !b.live(a) || !b.live(c) { continue; }
            if b.meta[a].world != b.meta[c].world || b.meta[a].held || b.meta[c].held { continue; }
            if !b.meta[a].prepared && !b.meta[c].prepared { continue; }
            for id in [a, c] {
                if b.inv_mass[id] == 0.0 { continue; }
                b.meta[id].near = true;
                if self.sleep.sleeping(id) {
                    woke |= self.sleep.wake(b, id, &mut self.events);
                }
            }
        }
        self.sleep_changed |= woke;
        woke
    }

    /// Resample independent drives on the world grid using the last solved velocity.
    /// A faster start may interrupt a pose already advanced in this callback.
    #[doc(hidden)]
    pub fn driven_starts(&mut self, schedule: rows::Schedule) -> bool {
        let tick = schedule.first + schedule.slice;
        let b = &mut self.bodies;
        let mut starts = false;
        let mut changed = false;
        for &id in &self.driven_bodies {
            let m = &mut b.meta[id];
            let Some(limit) = m.driven_rate.ceiling else { continue };
            if limit == 0 { continue; }
            let old = m.clock();
            let velocity = b.velocity.linear[id];
            let want = match m.flight_shape {
                shape @ (FlightShape::Block { .. } | FlightShape::Cube { .. }) if m.driven_rate.coupled || m.single_pair && m.near =>
                    shape.stride(velocity, b.velocity.spin[id]),
                shape @ (FlightShape::Cube { .. } | FlightShape::Ball { .. }) if m.pair_epoch != b.pair_epoch =>
                    shape.stride(velocity, b.velocity.spin[id]),
                FlightShape::Cube { speed_cut, .. } => cube_stride(velocity, speed_cut),
                _ => box_stride(velocity.length(), linear_speed_cut(m.min_edge)),
            };
            let cold = m.first && schedule.slice == 0;
            m.stride = m.driven_rate.select(old, tick, cold, want, limit);
            let clock = m.clock();
            changed |= m.stride != old.stride || clock.rate_change != old.rate_change;
        }
        changed |= self.contacts.synchronize(b, &self.driven_bodies, tick, schedule.slice);
        for &id in &self.driven_bodies {
            let m = &b.meta[id];
            if !m.driven_rate.ceiling.is_some_and(|limit| limit > 0) || m.clock().starting(tick).is_none() { continue; }
            starts |= m.pair_epoch != b.pair_epoch;
            if m.through > schedule.slice {
                let (position, rotation) = b.intermediate_pose(id, schedule.slice);
                let m = &mut b.meta[id];
                let unused = (m.through - schedule.slice) as f32 / 240.0;
                m.through = schedule.slice;
                m.last_pose_dt = (m.last_pose_dt - unused).max(0.0);
                b.pos[id] = position;
                if rotation != b.rot[id] { b.orientation(id, rotation); }
                b.place_shapes(id);
            }
        }
        if changed { self.sources.world_clock.reset(false); }
        starts
    }

    #[doc(hidden)]
    pub fn retire_invalid_on_next_slice(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup) -> bool {
        debug_assert_eq!(self.prepared, self.bodies.awake.len());
        let mut pending = std::mem::take(self.sources.invalid_rotations.get_mut());
        let mut removed = false;
        for id in pending.drain(..) {
            if !self.bodies.live(id) { continue; }
            self.fallen.retire_invalid(engine, state, setup, &self.bodies, id);
            let body = &mut self.bodies.meta[id];
            body.publish_awake(&mut self.awake_parts, 0);
            self.pending.add(body.root);
            self.contacts.invalidate(body.shapes.clone());
            self.broad.remove(body.shapes.clone());
            self.samples.retire(&self.bodies, id);
            self.bodies.invalidate(id);
            removed = true;
        }
        *self.sources.invalid_rotations.get_mut() = pending;
        if removed {
            // Every body left in the compact awake list was prepared on the preceding slice.
            self.prepared = self.bodies.awake.len();
            self.contacts.finish_edits();
        }
        removed
    }
}
