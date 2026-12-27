use std::{cell::RefCell, rc::Rc, sync::Arc};
use glam::{Affine3A, Mat3};
use rustc_hash::FxHashMap;
use crate::{ClassId, InstanceId, Reflection, State};
use crate::world::{frame, joints, world_root_of};
use super::super::{collide::Pose, rows::{self, BodyChange, BodyId, Step}};
use super::activity::{Activity, Membership};
use super::{axes::{End, Frame, Pair}, properties::{Keys, Props}, rocket::Flight, startup::Startup, Drive, Kind};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::movers::registry::in_kinds;
use in_kinds::Launch;

#[doc(hidden)]
pub type Movers = Rc<RefCell<Registry>>;

#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Attachment { part: InstanceId, local: Affine3A }

impl Attachment {
    fn end(&self, step: &Step<'_>, body: BodyId) -> Option<End> {
        let local = Pose { pos: self.local.translation.into(), rot: Mat3::from(self.local.matrix3) };
        let pose = step.part_pose(self.part)?.compose(local);
        let (linear, spin) = step.velocities(body);
        Some(End { body, pose, centre: step.centre(body), linear, spin })
    }
}

#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Binding { first: Attachment, second: Option<Attachment> }

impl Binding {
    pub fn parts(self) -> [Option<InstanceId>; 2] { [Some(self.first.part), self.second.map(|b| b.part)] }

    pub fn resolve(&self, step: &Step<'_>, bodies: [Option<BodyId>; 2]) -> Option<Pair> {
        Some(Pair { driven: self.first.end(step, bodies[0]?)?,
            reference: match self.second { Some(b) => Some(b.end(step, bodies[1]?)?), None => None } })
    }

    #[doc(hidden)]
    pub fn wake(&self, state: &mut State) {
        rows::wake(state, self.first.part);
        if let Some(b) = self.second { rows::wake(state, b.part); }
    }

    #[doc(hidden)]
    pub fn includes(&self, part: InstanceId) -> bool { self.first.part == part || self.second.is_some_and(|b| b.part == part) }
}

#[doc(hidden)]
pub struct Entry {
    #[doc(hidden)]
    pub id: InstanceId,
    #[doc(hidden)]
    pub binding: Binding,
    #[doc(hidden)]
    pub membership: Membership,
    #[doc(hidden)]
    pub drive: Drive,
    #[doc(hidden)]
    pub flight: Flight,
    #[doc(hidden)]
    pub startup: Option<Startup>,
}

#[doc(hidden)]
pub struct Layout {
    #[doc(hidden)]
    pub r: Arc<Reflection>,
    #[doc(hidden)]
    pub keys: Keys,
    #[doc(hidden)]
    pub classes: Vec<(ClassId, Kind)>,
    #[doc(hidden)]
    pub by_class: Vec<Option<Kind>>,
    #[doc(hidden)]
    pub part: ClassId,
    #[doc(hidden)]
    pub attachment: ClassId,
    #[doc(hidden)]
    pub world: ClassId,
    #[doc(hidden)]
    pub bone: Option<ClassId>,
}

impl Layout {
    fn props<'a>(&'a self, state: &'a State, id: InstanceId) -> Props<'a> {
        Props { state, r: &self.r, id, k: &self.keys }
    }

    fn attachment(&self, state: &State, id: InstanceId) -> Option<Attachment> {
        // WorldCFrame composes nested attachment frames up to the part. Keep the local product on
        // assignment so each substep need only compose it with the current welded member pose.
        let mut local = frame::affine_of(state.dom.raw_get(id, self.keys.cframe));
        let mut parent = state.dom.parent_of(id);
        while let Some(node) = parent {
            let class = self.r.class(state.dom.at(node).class);
            if class.is_a(self.part) { return Some(Attachment { part: node, local }); }
            if class.is_a(self.attachment) {
                let mut next = frame::affine_of(state.dom.raw_get(node, self.keys.cframe));
                if self.bone.is_some_and(|bone| class.is_a(bone)) { next *= frame::affine_of(state.dom.raw_get(node, self.keys.transform)); }
                local = next * local;
            }
            parent = state.dom.parent_of(node);
        }
        None
    }

    fn binding(&self, p: &Props<'_>, kind: Kind) -> Option<Binding> {
        let s = p.state;
        let k = p.k;
        let world = world_root_of(s, &self.r, self.world, p.id)?;
        if !kind.modern() {
            let part = s.dom.parent_of(p.id)?;
            if !self.r.class(s.dom.at(part).class).is_a(self.part) { return None; }
            return Some(Binding { first: Attachment { part, local: Affine3A::IDENTITY }, second: None });
        }
        if !p.boolean(k.enabled) { return None; }
        let first = self.attachment(s, p.reference(k.attachment0)?)?;
        let other = p.reference(k.attachment1);
        let needs_second = match kind {
            Kind::LineForce => true,
            Kind::AlignPosition => p.choice(k.mode) == "TwoAttachment" ||
                p.choice(k.limit_mode) == "PerAxis" && p.frame(k.force_relative) == Frame::Second,
            Kind::AlignOrientation => p.choice(k.mode) == "TwoAttachment",
            Kind::LinearVelocity | Kind::AngularVelocity => p.frame(k.relative) == Frame::Second,
            Kind::VectorForce | Kind::Torque => other.is_some() || p.frame(k.relative) == Frame::Second,
            _ => false,
        };
        let second = if needs_second { Some(self.attachment(s, other?)?) } else { None };
        let same_world = |a: Attachment| world_root_of(s, &self.r, self.world, a.part) == Some(world);
        if !same_world(first) || second.is_some_and(|b| !same_world(b) || b.part == first.part) { return None; }
        Some(Binding { first, second })
    }

    pub fn active(&self, state: &mut State, id: InstanceId, kind: Kind) -> bool {
        // 0.747 joint-membership: a world-frame velocity mover ignores Attachment1, including
        // a welded or cross-world partner; two-attachment drives need distinct assemblies and one free end.
        let Some(binding) = self.binding(&self.props(state, id), kind) else { return false };
        let Some(a) = joints::root_part(state, &self.r, binding.first.part) else { return false };
        let fixed = state.dom.boolean(a, self.keys.anchored) == Some(true);
        match binding.second {
            None => !fixed,
            Some(b) => joints::root_part(state, &self.r, b.part).is_some_and(|b| a != b && (!fixed || state.dom.boolean(b, self.keys.anchored) != Some(true))),
        }
    }
}

#[doc(hidden)]
pub struct Registry {
    #[doc(hidden)]
    pub layout: Layout,
    #[doc(hidden)]
    pub entries: Vec<Entry>,
    #[doc(hidden)]
    pub activity: Activity,
    #[doc(hidden)]
    pub by_id: FxHashMap<InstanceId, usize>,
    #[doc(hidden)]
    pub launches: FxHashMap<InstanceId, Launch>,
    #[doc(hidden)]
    pub check_reached: Vec<(usize, InstanceId)>,
    #[doc(hidden)]
    pub suspended: FxHashMap<InstanceId, (InstanceId, Startup)>,
    /// Registry index, first row in this source’s solved slice, and row count.
    #[doc(hidden)]
    pub feedback_rows: Vec<(usize, usize, usize)>,
    /// The bodies rigid alignments still carry to their goals.
    #[doc(hidden)]
    pub carried: Vec<BodyId>,
    #[doc(hidden)]
    pub recheck: Vec<(InstanceId, Kind)>,
    #[doc(hidden)]
    pub reached: Vec<InstanceId>,
    #[doc(hidden)]
    pub pending_signals: Vec<InstanceId>,
}

impl Registry {
    pub fn connections(&self) -> impl Iterator<Item = (&Entry, rows::Connection)> {
        self.activity.awake.iter().filter_map(|&index| {
            let entry = &self.entries[index];
            let [Some(a), b] = entry.membership.bodies else { return None };
            Some((entry, rows::Connection { owner: entry.id, bodies: [a, b.unwrap_or(a)] }))
        })
    }

    pub fn bodies_changed(&mut self, step: &Step<'_>, changes: &[BodyChange]) {
        self.activity.changed(step, changes, &mut self.entries, &self.by_id);
    }

    pub fn publish(&mut self, state: &State) {
        for (index, id) in self.check_reached.drain(..) {
            let index = if self.entries.get(index).is_some_and(|entry| entry.id == id) { index }
                else if let Some(&moved) = self.by_id.get(&id) { moved } else { continue };
            let entry = &mut self.entries[index];
            let part = entry.binding.first.part;
            let hit = match &entry.drive {
                Drive::Rocket(r) => r.reached_after_step(state, part),
                _ => false,
            };
            if !entry.flight.reached && hit {
                entry.flight.reached = true;
                self.reached.push(entry.id);
            }
        }
        for id in self.reached.drain(..) {
            if let Some(launch) = self.launches.get_mut(&id) && !launch.reached {
                launch.reached = true;
                self.pending_signals.push(id);
            }
        }
    }

    #[doc(hidden)]
    pub fn remove(&mut self, state: &mut State, id: InstanceId) {
        if let Some(index) = self.by_id.remove(&id) {
            self.activity.assign(&mut self.entries, index, [None; 2]);
            let old = self.entries.swap_remove(index);
            self.activity.unsubscribe(id, old.binding);
            old.binding.wake(state);
            if let Some(moved) = self.entries.get(index) {
                self.by_id.insert(moved.id, index);
                self.activity.moved(&moved.membership, index);
            }
        }
    }

    #[doc(hidden)]
    pub fn sync(&mut self, state: &mut State, id: InstanceId, kind: Kind, changed: bool) {
        let props = self.layout.props(state, id);
        let binding = self.layout.binding(&props, kind);
        let launch = self.launches.get(&id).copied().unwrap_or_default();
        let Some(binding) = binding.filter(|_| kind != Kind::RocketPropulsion || launch.fired) else {
            if kind.modern() && !props.boolean(self.layout.keys.enabled)
                && let Some(&index) = self.by_id.get(&id) {
                let entry = &mut self.entries[index];
                if let Some(startup) = entry.startup.take() {
                    self.suspended.insert(id, (entry.binding.first.part, startup));
                }
            }
            self.remove(state, id);
            return;
        };
        let index = if let Some(&index) = self.by_id.get(&id) {
            let entry = &mut self.entries[index];
            if !changed && entry.binding == binding { return; }
            let mut next = Drive::read(kind, &props);
            if entry.binding.parts() == binding.parts() {
                match (&entry.drive, &mut next) {
                    (Drive::Gyro(previous), Drive::Gyro(current)) => current.first_start = previous.first_start,
                    (Drive::Alignment(previous), Drive::Alignment(current)) => current.retain_history(previous),
                    _ => {}
                }
            }
            entry.drive = next;
            entry.binding.wake(state);
            if entry.binding.parts() != binding.parts() {
                entry.startup = kind.sampled_drive().then(Startup::default);
                self.activity.unsubscribe(id, entry.binding);
                self.activity.subscribe(id, binding);
            }
            entry.binding = binding;
            index
        } else {
            let drive = Drive::read(kind, &props);
            let mut flight = Flight::default();
            flight.reset(launch.reached);
            let index = self.entries.len();
            self.by_id.insert(id, index);
            self.activity.subscribe(id, binding);
            let startup = kind.sampled_drive().then(|| self.suspended.remove(&id)
                .filter(|(part, _)| *part == binding.first.part)
                .map(|(_, startup)| startup).unwrap_or_default());
            self.entries.push(Entry { id, binding, membership: Membership::default(), drive, flight, startup });
            index
        };
        if matches!(&self.entries[index].drive, Drive::Alignment(a) if a.rigid) && self.carried.capacity() < 2 * self.entries.len() {
            self.carried.reserve(2 * self.entries.len() - self.carried.len());
        }
        if (kind.sampled_drive() || matches!(&self.entries[index].drive, Drive::Alignment(a) if a.twist_impulse.is_some()))
            && self.feedback_rows.capacity() < self.entries.len() {
            self.feedback_rows.reserve(self.entries.len() - self.feedback_rows.len());
        }
        let bodies = self.activity.resolve(state, &self.layout.r, binding);
        self.activity.assign(&mut self.entries, index, bodies);
        binding.wake(state);
    }

    #[doc(hidden)]
    pub fn sync_all(&mut self, state: &mut State) {
        // These class indices also cover place loads and whole models parented in one operation.
        // Only a hierarchy or attachment edit walks them. Unparented templates generate no solver work.
        let mut pending = std::mem::take(&mut self.recheck);
        for &(class, kind) in &self.layout.classes {
            if let Some(slots) = state.dom.tracked_slots(class) {
                pending.extend(slots.iter().filter_map(|&slot| state.dom.id_at_slot(slot)).map(|id| (id, kind)));
            }
        }
        for (id, kind) in pending.drain(..) { self.sync(state, id, kind, false); }
        self.recheck = pending;
    }

    pub fn fire(&mut self, state: &mut State, id: InstanceId, on: bool) {
        let launch = self.launches.entry(id).or_default();
        launch.fired = on;
        // rocket-propulsion, two 0.747 takes: a radius-12 target signalled at 5 and 145.
        // Aborting and firing at frame 179 did not signal the same target a second time.
        let reached = launch.reached;
        let count = self.launches.len();
        if self.check_reached.capacity() < count { self.check_reached.reserve(count - self.check_reached.len()); }
        for queue in [&mut self.reached, &mut self.pending_signals] {
            if queue.capacity() < count { queue.reserve(count - queue.len()); }
        }
        self.sync(state, id, Kind::RocketPropulsion, true);
        if let Some(&index) = self.by_id.get(&id) { self.entries[index].flight.reset(reached); }
    }
}
