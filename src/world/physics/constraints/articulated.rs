use std::{cell::RefCell, rc::Rc};
use glam::Mat3;
use rustc_hash::FxHashMap;
use crate::{Engine, InstanceId, State, reflection::{ClassId, NameId}, value::Value, world::{self, frame, joints}};
use super::super::{collide::Pose, rows::{self, BodyChange, BodyChangeKind, BodyId, Connection, Row, Source, Step}};
use super::{Inputs, Keys, Pair, Rows, Warm, animation::Animation, ball_socket::BallSocket, cylindrical::Cylindrical,
    distance::{Plane, Rod, Rope, Spring}, hinge::Hinge, prismatic::Prismatic, torsion::Torsion, universal::Universal};

#[doc(hidden)]
pub use r_engine_solver::world::physics::constraints::articulated::in_solver;
pub(crate) mod in_engine;
pub(crate) use in_solver::{CLASSES, Kind, pose, rotate_hinge};
use in_solver::{End, destroy_reuses_pass};
use crate::world::physics::constraints::articulated::in_engine::KindInEngine as _;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Settings {
    Hinge(Hinge),
    Socket(BallSocket),
    Slider(Prismatic),
    Cylinder(Cylindrical),
    Universal(Universal),
    Rod(Rod),
    Rope(Rope),
    Spring(Spring),
    Torsion(Torsion),
    Plane(Plane),
    Animation(Animation),
}

fn attachment_part(state: &State, engine: &Engine, attachment: InstanceId) -> Option<InstanceId> {
    let mut parent = state.dom.parent_of(attachment)?;
    loop {
        let class = state.dom.at(parent).class;
        if engine.reflection.is_a(class, "BasePart") { return Some(parent); }
        if engine.reflection.is_a(class, "WorldRoot") { return None; }
        parent = state.dom.parent_of(parent)?;
    }
}

impl Keys {
    pub fn attachments(&self, state: &State, joint: InstanceId) -> Option<[InstanceId; 2]> {
        let find = |name| match state.dom.raw_get(joint, name) {
            Some(Value::Instance(id)) if state.dom.get(*id).is_some() => Some(*id),
            _ => None,
        };
        Some([find(self.ends[0])?, find(self.ends[1])?])
    }

    /// A Rotate's ends: its two parts while it is active (world/joints.rs `rotate_parts`: Enabled, in their world or in
    /// JointsService), at C0 and C1 turned so that the hinge's axis, a HingeConstraint attachment's X, is the joint frame's Z,
    /// the axis a legacy Motor turns about.
    fn rotate_ends(&self, state: &State, engine: &Engine, joint: InstanceId) -> Option<[End; 2]> {
        let parts = joints::rotate_parts(state, &engine.reflection, joint)?;
        let world = joints::world_root(state, &engine.reflection, parts[0])?;
        if !state.dom.is_descendant_of(world, engine.world().game) { return None; }
        let turn = Mat3::from_cols(glam::Vec3::Z, glam::Vec3::Y, -glam::Vec3::X);
        let end = |part, frame| {
            let local = pose(frame::affine_of(state.dom.raw_get(joint, frame)));
            End { attachment: joint, part, local: Pose { pos: local.pos, rot: local.rot * turn } }
        };
        Some([end(parts[0], self.rotate[2]), end(parts[1], self.rotate[3])])
    }

    fn endpoints(&self, state: &State, engine: &Engine, joint: InstanceId) -> Option<[End; 2]> {
        if state.dom.boolean(joint, self.enabled) == Some(false) { return None; }
        let world = joints::world_root(state, &engine.reflection, joint)?;
        if !state.dom.is_descendant_of(world, engine.world().game) { return None; }
        let endpoint = |attachment| {
            let part = attachment_part(state, engine, attachment)?;
            if joints::world_root(state, &engine.reflection, part) != Some(world) { return None; }
            let local = if state.dom.parent_of(attachment) == Some(part) {
                frame::affine_of(state.dom.raw_get(attachment, self.cframe))
            } else {
                world::world_cframe(state, engine, part).inverse() * world::world_cframe(state, engine, attachment)
            };
            Some(End { attachment, part, local: pose(local) })
        };
        let [a, b] = self.attachments(state, joint)?;
        let ends = [endpoint(a)?, endpoint(b)?];
        (ends[0].part != ends[1].part).then_some(ends)
    }
}

#[doc(hidden)]
pub struct Joint {
    id: InstanceId,
    ends: [End; 2],
    settings: Settings,
    active: bool,
    warm: Warm,
    bodies: [Option<BodyId>; 2],
    running_slot: Option<usize>,
    pending_bind: bool,
}

impl Joint {
    fn is_pivot(&self) -> bool {
        matches!(self.settings, Settings::Hinge(_) | Settings::Socket(_) | Settings::Universal(_))
    }

    fn edit_pivot(&self, state: &mut State, added: bool) {
        // Studio 0.747 joint-pair-free-axes and joint-welded-contact: direct
        // pivots suppress contact. A welded neighbour or a rail still collides.
        if self.is_pivot() && let Some(scene) = &mut state.physics {
            scene.broad.pivots.edit(self.ends.map(|end| end.part), added);
        }
    }

    #[doc(hidden)]
    pub fn check_active(&mut self, state: &mut State, engine: &Engine) -> bool {
        // Studio 0.747 joint-coordinate-reads, two takes: disabling or clearing
        // an end acts immediately. A new or restored connection first reports
        // Active after physics has registered it. A sleeping connection persists.
        if self.active {
            let roots = self.ends.map(|end| joints::root_part(state, &engine.reflection, end.part));
            self.active = matches!(roots, [Some(a), Some(b)] if a != b &&
                !(joints::is_anchored(state, a) && joints::is_anchored(state, b)));
        }
        self.active
    }

    fn wake(&self, state: &mut State) {
        for end in self.ends { rows::wake(state, end.part); }
    }

    fn emit(&mut self, step: &Step<'_>, keys: &Keys, output: &mut Vec<Row>, base: usize) {
        self.warm.begin(output.len() - base);
        let [Some(a), Some(b)] = self.bodies else { return };
        let Some(pair) = Pair::new(step, [a, b], self.ends.map(|end| end.part), self.ends.map(|end| end.local)) else { return };
        let mut rows = Rows { output, warm: &mut self.warm };
        match self.settings {
            Settings::Hinge(j) => j.emit(&pair, &mut rows),
            Settings::Socket(j) => j.emit(&pair, &mut rows),
            Settings::Slider(j) => j.emit(&pair, &mut rows),
            Settings::Cylinder(j) => j.emit(&pair, &mut rows),
            Settings::Universal(j) => j.emit(&pair, &mut rows),
            Settings::Rod(j) => j.emit(&pair, &mut rows),
            Settings::Rope(j) => j.emit(&pair, &mut rows),
            Settings::Spring(j) => j.emit(step, &pair, &mut rows),
            Settings::Torsion(j) => j.emit(step, &pair, &mut rows),
            Settings::Plane(j) => j.emit(&pair, &mut rows),
            Settings::Animation(j) => j.emit(step, keys, self.id, &pair, &mut rows),
        }
        let emitted = &mut rows.output[base + rows.warm.start..];
        pair.apply_fixed_motion(emitted);
        for row in emitted { row.mechanism = Some(self.id); }
    }
}

// The editing hooks maintain the dense list used by the substep. The slot
// lookup and hierarchy walks only run when the scene or its controls change.
#[doc(hidden)]
pub struct Registry {
    #[doc(hidden)]
    pub keys: Rc<Keys>,
    #[doc(hidden)]
    pub kinds: Vec<Option<Kind>>,
    #[doc(hidden)]
    pub classes: Vec<(ClassId, Kind)>,
    #[doc(hidden)]
    pub joints: Vec<Joint>,
    #[doc(hidden)]
    pub index: FxHashMap<InstanceId, usize>,
    #[doc(hidden)]
    pub pending: Vec<(InstanceId, Kind)>,
    #[doc(hidden)]
    pub part_users: FxHashMap<InstanceId, Vec<InstanceId>>,
    #[doc(hidden)]
    pub body_users: Vec<Vec<InstanceId>>,
    #[doc(hidden)]
    pub awake: Vec<bool>,
    #[doc(hidden)]
    pub binding: Vec<InstanceId>,
    #[doc(hidden)]
    pub changed_users: Vec<InstanceId>,
    #[doc(hidden)]
    pub running: Vec<usize>,
    #[doc(hidden)]
    pub emitted: Vec<usize>,
    /// The script Destroy call whose root's detach made the last pass over every constraint ([`Registry::update_all`]), with the
    /// DOM's write and direct-write versions then: while that call goes on and nothing was written since, another pass finds
    /// what that one left (`Registry::destroyed_inside`)
    #[doc(hidden)]
    pub fresh: Option<(u64, u64, u64)>,
}

impl Registry {
    fn connections(&mut self, step: &Step<'_>, out: &mut Vec<Connection>) {
        self.bind(step);
        for &slot in &self.running {
            let joint = &self.joints[slot];
            if let [Some(a), Some(b)] = joint.bodies { out.push(Connection { owner: joint.id, bodies: [a, b] }); }
        }
    }

    fn set_running(&mut self, slot: usize, running: bool) {
        let at = &mut self.joints[slot].running_slot;
        if running {
            if at.is_none() {
                *at = Some(self.running.len());
                self.running.push(slot);
            }
        } else if let Some(i) = at.take() {
            self.running.swap_remove(i);
            if let Some(&moved) = self.running.get(i) { self.joints[moved].running_slot = Some(i); }
        }
    }

    fn forget_ends(&mut self, state: &mut State, slot: usize) {
        let joint = &mut self.joints[slot];
        joint.edit_pivot(state, false);
        for end in joint.ends {
            if let Some(list) = self.part_users.get_mut(&end.part) {
                list.retain(|&id| id != joint.id);
                if list.is_empty() {
                    self.part_users.remove(&end.part);
                    rows::release_endpoint(state, end.part);
                }
            }
        }
        for body in joint.bodies.into_iter().flatten() { self.body_users[body].retain(|&id| id != joint.id); }
        joint.bodies = [None; 2];
        self.set_running(slot, false);
    }

    fn mark(&mut self, id: InstanceId) {
        if let Some(&slot) = self.index.get(&id) && !self.joints[slot].pending_bind {
            self.joints[slot].pending_bind = true;
            self.binding.push(id);
        }
    }

    fn track_ends(&mut self, state: &mut State, slot: usize) {
        let joint = &self.joints[slot];
        joint.edit_pivot(state, true);
        for end in joint.ends {
            let users = self.part_users.entry(end.part).or_default();
            if users.is_empty() { rows::retain_endpoint(state, end.part); }
            users.push(joint.id);
        }
        self.mark(joint.id);
    }

    fn bind(&mut self, step: &Step<'_>) {
        let mut pending = std::mem::take(&mut self.binding);
        for id in pending.drain(..) {
            let Some(&slot) = self.index.get(&id) else { continue };
            let joint = &mut self.joints[slot];
            joint.pending_bind = false;
            let bodies = joint.ends.map(|e| step.body(e.part));
            if bodies != joint.bodies {
                for body in joint.bodies.into_iter().flatten() { self.body_users[body].retain(|&owner| owner != id); }
                for body in bodies.into_iter().flatten() {
                    if self.body_users.len() <= body { self.body_users.resize_with(body + 1, Vec::new); }
                    self.body_users[body].push(id);
                }
                joint.bodies = bodies;
                joint.warm.restart();
            }
            let valid = matches!(bodies, [Some(a), Some(b)] if a != b &&
                (step.inverse_mass(a) > 0.0 || step.inverse_mass(b) > 0.0));
            let running = valid && matches!(bodies, [Some(a), Some(b)] if
                (self.awake.get(a) == Some(&true) || self.awake.get(b) == Some(&true) || step.awake(a) || step.awake(b)));
            // Registration precedes the first solver row. A three-slot callback can contain
            // no coarse start at all (Studio 0.751 joint-coordinate-reads, reenabled-next).
            joint.active = valid && (joint.active || running);
            self.set_running(slot, running);
        }
        self.binding = pending;
    }

    fn bodies_changed(&mut self, step: &Step<'_>, changes: &[BodyChange]) {
        if self.joints.is_empty() { self.awake.clear(); return; }
        if !self.binding.is_empty() || changes.iter().any(|c| matches!(c.kind, BodyChangeKind::Added | BodyChangeKind::Changed)) {
            for b in step.awake_bodies() {
                if self.awake.len() <= b { self.awake.resize(b + 1, false); }
                self.awake[b] = true;
            }
        }
        let mut affected = std::mem::take(&mut self.changed_users);
        for change in changes {
            let b = change.body;
            if self.awake.len() <= b { self.awake.resize(b + 1, false); }
            match change.kind {
                BodyChangeKind::Removed | BodyChangeKind::Slept => self.awake[b] = false,
                BodyChangeKind::Woke => self.awake[b] = true,
                BodyChangeKind::Added | BodyChangeKind::Changed => {
                    self.awake[b] |= step.awake(b);
                    for &part in step.parts(b) {
                        if let Some(users) = self.part_users.get(&part) { affected.extend_from_slice(users); }
                    }
                }
            }
            if let Some(users) = self.body_users.get(b) { affected.extend_from_slice(users); }
        }
        for id in affected.drain(..) { self.mark(id); }
        self.changed_users = affected;
        self.bind(step);
    }

    /// Whether `id`, which a script's Destroy just took from `old_parent` (itself destroyed and taken out by the same call), moved
    /// where no pass over every constraint can find anything new: the call's root was taken out by a pass of its own and nothing
    /// was written since. Every instance of the subtree was out of the DataModel since then and stays out, so no constraint of it
    /// or with an end in it can join the solve, and no other constraint read anything that changed: the pass would find each
    /// constraint as the last one left it. (A Model's PrimaryPart let go, an engine write during the call, moves the versions
    /// on: the next move makes a pass again.)
    #[doc(hidden)]
    pub fn destroyed_inside(&self, state: &State, id: InstanceId, old_parent: Option<InstanceId>, new_parent: Option<InstanceId>) -> bool {
        let Some(call) = state.dom.destroy_call else { return false };
        new_parent.is_none()
            && self.fresh == Some((call, state.dom.write_version, state.dom.direct_version))
            && state.dom.at(id).has(crate::dom::flags::DESTROYED)
            && old_parent.and_then(|parent| state.dom.get(parent)).is_some_and(|parent| parent.has(crate::dom::flags::DESTROYED) && parent.parent.is_none())
            && destroy_reuses_pass()
    }

    /// After a pass over every constraint ([`Registry::update_all`]) that a script's Destroy made as it took `id` out: what the
    /// moves of the rest of its subtree may reuse ([`Registry::destroyed_inside`])
    #[doc(hidden)]
    pub fn note_pass(&mut self, state: &State, id: InstanceId, new_parent: Option<InstanceId>) {
        self.fresh = match state.dom.destroy_call {
            Some(call) if new_parent.is_none() && state.dom.at(id).has(crate::dom::flags::DESTROYED) => Some((call, state.dom.write_version, state.dom.direct_version)),
            _ => None,
        };
    }

    #[doc(hidden)]
    pub fn remove(&mut self, state: &mut State, id: InstanceId) {
        let Some(slot) = self.index.remove(&id) else { return };
        self.joints[slot].wake(state);
        self.forget_ends(state, slot);
        self.joints.swap_remove(slot);
        if let Some(other) = self.joints.get(slot) {
            self.index.insert(other.id, slot);
            if let Some(at) = other.running_slot { self.running[at] = slot; }
        }
    }

    #[doc(hidden)]
    pub fn update(&mut self, state: &mut State, engine: &Engine, id: InstanceId, kind: Kind) {
        let ends = if matches!(kind, Kind::Rotate | Kind::DrivenRotate) { self.keys.rotate_ends(state, engine, id) } else { self.keys.endpoints(state, engine, id) };
        let Some(ends) = ends else {
            self.remove(state, id);
            return;
        };
        let Some(settings) = kind.read(&Inputs { keys: &self.keys, state, id }) else {
            self.remove(state, id);
            return;
        };
        if let Some(&slot) = self.index.get(&id) {
            let changed_ends = self.joints[slot].ends != ends;
            if !changed_ends && self.joints[slot].settings == settings { return; }
            self.joints[slot].wake(state);
            let changed_parts = self.joints[slot].ends.map(|e| e.part) != ends.map(|e| e.part);
            if changed_parts { self.forget_ends(state, slot); }
            let joint = &mut self.joints[slot];
            if changed_ends { joint.warm.restart(); }
            if joint.ends.map(|e| (e.part, e.attachment)) != ends.map(|e| (e.part, e.attachment)) {
                joint.active = false;
            }
            joint.ends = ends;
            joint.settings = settings;
            joint.wake(state);
            if changed_parts { self.track_ends(state, slot); }
            else if changed_ends { self.mark(id); }
        } else {
            self.index.insert(id, self.joints.len());
            let joint = Joint { id, ends, settings, active: false, warm: Warm::default(),
                bodies: [None; 2], running_slot: None, pending_bind: false };
            joint.wake(state);
            self.joints.push(joint);
            self.track_ends(state, self.joints.len() - 1);
        }
    }

    #[doc(hidden)]
    pub fn update_all(&mut self, state: &mut State, engine: &Engine) {
        if crate::testing::on() {
            PASSES.with(|passes| passes.set(passes.get() + 1));
        }
        self.fresh = None;
        let mut pending = std::mem::take(&mut self.pending);
        for &(class, kind) in &self.classes {
            if let Some(slots) = state.dom.tracked_slots(class) {
                pending.extend(slots.iter().filter_map(|&slot| Some((state.dom.id_at_slot(slot)?, kind))));
            }
        }
        for (id, kind) in pending.drain(..) { self.update(state, engine, id, kind); }
        self.pending = pending;
    }

    /// Reads again each Rotate, RotateP and RotateV whose Part0 or Part1 is `part` (none unless `R_ENGINE_ROTATE_HINGE` registered them).
    /// It looks at every one of them, a property read each, for each part that enters or leaves the tree alone.
    #[doc(hidden)]
    pub fn update_rotates(&mut self, state: &mut State, engine: &Engine, part: InstanceId) {
        let mut pending = std::mem::take(&mut self.pending);
        for &(class, kind) in &self.classes {
            if !matches!(kind, Kind::Rotate | Kind::DrivenRotate) { continue; }
            if let Some(slots) = state.dom.tracked_slots(class) {
                let ends = [self.keys.rotate[0], self.keys.rotate[1]];
                let holds = |id: InstanceId| ends.iter().any(|&end| matches!(state.dom.raw_get(id, end), Some(Value::Instance(held)) if *held == part));
                pending.extend(slots.iter().filter_map(|&slot| state.dom.id_at_slot(slot)).filter(|&id| holds(id)).map(|id| (id, kind)));
            }
        }
        for (id, kind) in pending.drain(..) { self.update(state, engine, id, kind); }
        self.pending = pending;
    }

    fn moved_part(&mut self, state: &mut State, part: InstanceId) {
        if self.joints.is_empty() || state.dom.home(part).is_none() { return; }
        let body = state.physics.as_ref().and_then(|scene| scene.bodies.find(part));
        let mut affected = std::mem::take(&mut self.changed_users);
        if let Some(users) = body.and_then(|id| self.body_users.get(id)) { affected.extend_from_slice(users); }
        if let Some(users) = self.part_users.get(&part) { affected.extend_from_slice(users); }
        // Hidden fixed parts share one inertial slot. Only wake users of the
        // authored part or a retained welded member on its actual assembly.
        for end in rows::retained_parts_at_root(state, part) {
            if *end != part && let Some(users) = self.part_users.get(end) { affected.extend_from_slice(users); }
        }
        affected.sort_unstable();
        affected.dedup();
        for id in affected.drain(..) {
            if let Some(&slot) = self.index.get(&id) { self.joints[slot].wake(state); }
        }
        self.changed_users = affected;
    }

    fn moved_attachment(&mut self, state: &mut State, engine: &Engine, attachment: InstanceId) {
        let Some(part) = attachment_part(state, engine, attachment) else { return };
        let Some(users) = self.part_users.get(&part) else { return };
        let nested = !state.dom.at(attachment).children.is_empty();
        let mut affected = std::mem::take(&mut self.changed_users);
        for &owner in users {
            let joint = &self.joints[self.index[&owner]];
            if joint.ends.iter().any(|e| e.part == part && (e.attachment == attachment ||
                nested && state.dom.get(e.attachment).is_some() && state.dom.is_descendant_of(e.attachment, attachment))) {
                affected.push(owner);
            }
        }
        for owner in affected.drain(..) {
            if let Some(kind) = state.dom.get(owner).and_then(|i| self.kinds[i.class as usize]) { self.update(state, engine, owner, kind); }
        }
        self.changed_users = affected;
    }

    #[doc(hidden)]
    pub fn changed(&mut self, state: &mut State, engine: &Engine, id: InstanceId, name: NameId) {
        self.fresh = None;
        let Some(instance) = state.dom.get(id) else { return };
        let class = instance.class;
        if let Some(kind) = self.kinds[class as usize] {
            self.update(state, engine, id, kind);
            return;
        }
        if self.joints.is_empty() { return; }
        if name == self.keys.anchored && joints::is_anchored(state, id) {
            let body = state.physics.as_ref().and_then(|scene| scene.bodies.find(id));
            let users = body.and_then(|b| self.body_users.get(b)).filter(|u| !u.is_empty()).or_else(|| self.part_users.get(&id));
            for owner in users.into_iter().flatten() {
                if let Some(&slot) = self.index.get(owner) { self.joints[slot].check_active(state, engine); }
            }
        } else if (name == self.keys.cframe || name == self.keys.transform) && engine.reflection.is_a(class, "Attachment") {
            self.moved_attachment(state, engine, id);
        } else if (name == self.keys.cframe || self.keys.part_motion.contains(&name)) && engine.reflection.is_a(class, "BasePart") {
            self.moved_part(state, id);
        }
    }
}

#[doc(hidden)]
pub struct Articulations(#[doc(hidden)] pub Rc<RefCell<Registry>>);

impl Source for Articulations {
    fn active(&self) -> bool {
        let registry = self.0.borrow();
        !registry.running.is_empty() || !registry.binding.is_empty()
    }

    fn bodies_changed(&mut self, step: &Step<'_>, changes: &[BodyChange]) { self.0.borrow_mut().bodies_changed(step, changes); }

    fn endpoints_changed(&mut self, step: &Step<'_>, parts: &[InstanceId]) {
        let mut registry = self.0.borrow_mut();
        let mut affected = std::mem::take(&mut registry.changed_users);
        for part in parts {
            if let Some(users) = registry.part_users.get(part) { affected.extend_from_slice(users); }
        }
        for id in affected.drain(..) { registry.mark(id); }
        registry.changed_users = affected;
        registry.bind(step);
    }

    fn connections(&mut self, step: &Step<'_>, out: &mut Vec<Connection>) {
        self.0.borrow_mut().connections(step, out);
    }

    fn emit(&mut self, step: &Step<'_>, rows: &mut Vec<Row>) {
        let base = rows.len();
        let mut registry = self.0.borrow_mut();
        registry.bind(step);
        let Registry { keys, running, joints, emitted, .. } = &mut *registry;
        emitted.clear();
        for &slot in running.iter() {
            let joint = &mut joints[slot];
            joint.emit(step, keys, rows, base);
            if joint.warm.count > 0 { emitted.push(slot); }
        }
    }

    fn solved(&mut self, rows: &[Row]) {
        if rows.is_empty() { return; }
        let mut registry = self.0.borrow_mut();
        let Registry { joints, emitted, .. } = &mut *registry;
        for slot in emitted.drain(..) {
            let joint = &mut joints[slot];
            joint.warm.solved(rows);
        }
    }
}

// (tests: how many passes over every constraint this thread made, Registry::update_all)
thread_local! {
    pub static PASSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

