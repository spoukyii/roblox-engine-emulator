use crate::{Engine, InstanceId, NameId, Reflection, State};
use crate::world::{gravity, joints};
use super::body::{Bodies, BodyId};


#[doc(hidden)]
pub struct FallenParts {
    #[doc(hidden)]
    pub invalid_mass: super::Parts,
    plane: Option<(NameId, NameId)>,
    #[doc(hidden)]
    pub parts: Vec<InstanceId>,
    /// Roots that were already published as moving bodies. Studio 0.749 events/fall-readmission
    /// and fall-readmission-late (phase 1 and 3 takes): a part that fell or left Workspace and came back
    /// moved one whole frame (60 studs/s -> 1 stud) in its first frame, while a stored, cloned, new or
    /// newly unanchored part took the birth interval (1.25 studs).
    #[doc(hidden)]
    pub stepped: rustc_hash::FxHashSet<InstanceId>,
    /// A returning root keeps its previous physical clock, even after the
    /// body slot has been recycled. New and newly unanchored roots start cold.
    #[doc(hidden)]
    pub departed: rustc_hash::FxHashMap<InstanceId, Option<super::rows::RateChange>>,
}

impl FallenParts {
    pub fn new(reflection: &Reflection) -> Self {
        Self {
            invalid_mass: super::Parts::default(),
            plane: reflection.name_id("FallHeightEnabled").zip(reflection.name_id("FallenPartsDestroyHeight")),
            parts: Vec::new(),
            stepped: rustc_hash::FxHashSet::default(),
            departed: rustc_hash::FxHashMap::default(),
        }
    }

    pub fn retire_invalid_mass(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup, bodies: &Bodies) {
        for &root in &self.invalid_mass.items {
            let Some(id) = bodies.find(root) else { continue };
            let body = &bodies.meta[id];
            if body.root != root || body.anchored || !body.mass.is_nan() { continue; }
            let parts = joints::assembly_parts(state, &engine.reflection, root);
            if parts.len() == 1 {
                publish_invalid_root(engine, state, setup, root);
            } else {
                // In Studio 0.747 events/invalid-mass-motion, a welded follower keeps
                // its last published motion if the assembly completed an earlier step.
                let input = super::motion_input(gravity::take_motion::<true>(state, setup, &parts, root));
                let motion = gravity::Motion { moved: glam::Vec3::NAN, single_pose: None, turn: glam::Quat::IDENTITY,
                    centre: None, linear: glam::Vec3::NAN, omega: input.spin };
                let affected = if body.first { &parts[..] } else { std::slice::from_ref(&root) };
                gravity::publish(state, &engine.reflection, &engine.hooks.borrow(), setup, affected, root, motion);
            }
            self.parts.extend_from_slice(&parts);
        }
        self.invalid_mass.clear();
    }

    pub fn retire_invalid(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup, bodies: &Bodies, id: BodyId) {
        let body = &bodies.meta[id];
        // In events/invalid-first-step the retained root reads all NaNs. In
        // events/fall-visual-members the welded follower retains its last finite transform.
        publish_invalid_root(engine, state, setup, body.root);
        if body.visual_parts == 0 {
            self.parts.extend_from_slice(&bodies.parts[body.parts.clone()]);
        } else {
            self.parts.extend_from_slice(&joints::assembly_parts(state, &engine.reflection, body.root));
        }
    }

    pub fn height(&self, state: &State, workspace: InstanceId) -> Option<f32> {
        let (enabled, height) = self.plane?;
        if state.dom.boolean(workspace, enabled) != Some(true) { return None; }
        state.dom.number(workspace, height).map(|height| height as f32)
    }
}

fn publish_invalid_root(engine: &Engine, state: &mut State, setup: &gravity::Setup, root: InstanceId) {
    let motion = gravity::Motion { moved: glam::Vec3::NAN, single_pose: None, linear: glam::Vec3::NAN,
        omega: glam::Vec3::NAN, turn: glam::Quat::IDENTITY, centre: None };
    gravity::publish_invalid_rotation(state, &engine.reflection, &engine.hooks.borrow(), setup, root, motion);
}
