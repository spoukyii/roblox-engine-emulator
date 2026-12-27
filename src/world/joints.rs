//! Rigid assemblies: parts joined by rigid joints move as one, as Roblox's kinematics move them.
//! The rigid joints are the JointInstances Weld, Snap, ManualWeld, Motor and Motor6D (Part1 =
//! Part0 * C0 * Transform * C1:Inverse(), Transform being a Motor6D's) and WeldConstraint (the
//! parts' relative CFrame when it was enabled, kept in its CFrame0 with State's 2 bit set, as the
//! place files Studio writes hold it).
//!
//! Rules (Roblox's documentation, BasePart / JointInstance / WeldConstraint / Motor6D and the
//! Assemblies guide; the root measured in a Studio 0.746 playing client, the rest not measured yet):
//! - A joint is active while it is Enabled, names two different parts that are in the same
//!   WorldRoot (the Workspace or a WorldModel) and is itself in that WorldRoot or in JointsService.
//!   Active joints link parts into assemblies; each assembly is a tree hanging from its root part.
//! - The root (BasePart.AssemblyRootPart, nil outside a WorldRoot): an anchored part (each anchored
//!   part roots its own assembly: a joint between two anchored trees, or one closing a cycle, does
//!   nothing), else a part that is not Massless, then the higher RootPriority, then the larger
//!   largest face area (the product of its two largest Size components, not rounded: 16.0004 beats
//!   16) times 20 for a Seat or VehicleSeat, 10 for a part named exactly HumanoidRootPart and 5 for
//!   one named exactly Torso (the RootPriority announcement's weights), then the later made part.
//! - Setting a part's CFrame moves its whole assembly with it, now (BasePart.CFrame): the root moves
//!   as the part moved, rigidly (its rotation stored as a script's write to it would be:
//!   frame::stored_rotation), and the rest follows its joints from the root. The joints never
//!   place the root, so a Motor6D.Transform set since the parts were last placed bends the limbs it
//!   drives and leaves the root (an anchored one above all) where the move puts it. The other
//!   parts' CFrames change without Changed events, as physics moves parts; engine hooks (the
//!   recorder) see them.
//! - Setting a part's Position, Orientation or Rotation moves that part alone: the C0 or C1 of each
//!   Weld or Motor6D joined to it is rewritten to keep it there, and each WeldConstraint joined to
//!   it takes the new relative CFrame (BasePart.Position).
//! - When a joint becomes active, or its C0 / C1 / Part0 / Part1 / Enabled change, or a part of it
//!   is anchored or unanchored, the root stays and the rest of its assembly moves to where the
//!   joints put it (JointInstance.C0). A WeldConstraint takes its parts' relative CFrame when
//!   Part0, Part1 or Enabled is set (it links them where they are) and, when it never had one, when
//!   it becomes active.
//! - Motor6D.Transform is applied in a batch after RunService.PreSimulation (Motor6D.Transform);
//!   in edit mode, where the simulation events never fire, at the start of each Heartbeat, before
//!   its resumptions (where play mode's simulation step runs; not documented).
//! - Model:PivotTo and Model:ScaleTo move many parts at once ([`begin_batch`] / [`end_batch`]):
//!   each assembly they touched settles at the end from its root, if they wrote it (a write of the
//!   value it already had counts), else from its root moved as the first part of it they wrote moved.
//! - A resolution puts each part exactly where its joints put it from the root, one a float step away too (Studio 0.751, client and
//!   server alike: tools/parity/probes/studio_assembly_centres.luau, over WeldConstraints and joint instances).
//!
//! Which world a part or a joint is in is read from the homes the dom keeps (dom.rs `Dom::home`: each
//! instance's nearest WorldRoot or JointsService ancestor, kept as the tree changes), never by walking up
//! the tree: a lookup costs a few lookups for each joint it meets, however deep its parts and joints are.
//! A playing client's assembly reads cost the same at any depth and joint count (Studio 0.747, a
//! headless client: an AssemblyRootPart read 0.04 us, AssemblyMass 0.03 and AssemblyCenterOfMass 0.03,
//! with 1 to 1,000 joints to parts 0 to 1,000 folders deep), and the work clock charges them its flat
//! read price.
//!
//! The index lists each part's joints in the order they were indexed under it, and each joint keeps its
//! place in its parts' lists ([`PartJoints`]): making, re-pointing or taking out a joint costs the same
//! however many joints name its parts (each used to search the part's whole list: 5 to 8.5 us a write
//! at 40,000 joints), and the joints a walk takes up come in the same order as before. Each list marks
//! which of its joints are in a world or JointsService, as the dom logs their homes (dom.rs
//! Dom::log_homes, taken before each walk: [`take_homes`]), and the walks look at those alone, as a
//! playing client does (Studio 0.747, headless: a part named by 10,000 welds outside every world
//! enters a world as fast as one named by none; each weld in a world that cannot link costs it 0.04
//! to 0.09 us). A Parent write that takes parts or joints into a world pays for its joints (cost.rs
//! joints_entering, [`entering_price`]): each joint in a world it looks at, each link it makes and each joint it brings in, and a
//! link change's price when a link it makes reaches a part that was in the world already.
//! The joints made before the index was first needed are taken in by one look at the dom ([`ensure_scanned`]), the later ones
//! by their Part0 / Part1 and Parent writes, and one made where it stands with no write (a lazy import's, or a model file's
//! mounted into a world later) as it is made ([`made_in_place`]), so such a model's welds link as the same model's made with
//! the place.
//!
//! Each list also marks which of its joints link the part now ([`relink`]: worked out again when a joint
//! is made, re-pointed, enabled or disabled, when its home or a part's world or class changes and when a
//! part is freed), and the walks take up those alone: a part's joints that cannot link (Part1 nil,
//! disabled, the other part in another world) cost its writes and reads nothing, as on a client. What a
//! walk finds is kept ([`Component`], for each of its parts) until something it depends on changes: a
//! link among its parts, or a part's Anchored, Massless, RootPriority, Size or Name ([`stored`], from
//! every write); so AssemblyRootPart, AssemblyMass and AssemblyCenterOfMass reads, and moves, walk no
//! joint while nothing changed, as a client keeps its assemblies resolved (Studio 0.747, headless: those
//! reads 0.03 to 0.08 us at 100 to 10,000 welds, linking or not). What a client does pay for is charged
//! (cost.rs, 2026-11-24): a CFrame write, PivotTo or BulkMoveTo each part it carries and each joint
//! between the moved assembly and another (BulkMoveTo not), a Position / Orientation / Rotation write
//! each joint it rewrites and, for each inside the part's assembly, each part of it, an Anchored write
//! each other part whose root or the root's anchoring it changes and each joint linking the part, a
//! velocity write each other part of the assembly. A change of the links (a joint enabled, disabled, re-pointed, taken into or out
//! of its world, or freed) splits or joins the kept components instead of walking them again, and in a settled component
//! places only what it moves ([`link_changed`]); it pays what a client spends ([`charge_link`]: each
//! assembly's first change in a frame by its parts, as a client's). A move works the centres of mass read
//! since the last one out again, so a read after it walks nothing ([`refresh_centres`]).
//!
//! AssemblyMass and AssemblyCenterOfMass are the assembly's, not the component's ([`assembly_body`],
//! Studio 0.747, client and server): inf for an assembly holding an anchored part (from the Anchored
//! write's own frame), its centre still its parts' worked out about the root, so each anchored part
//! welded to another reads its own assembly's; a Massless part weighs nothing but as its assembly's root
//! or outside every world. A velocity write sets the assembly's motion as a client keeps it, the
//! velocity of the root's position and the spin (world/gravity.rs assign), through the centre's offset
//! from the root ([`assembly_frame`]).
//!
//! Beside the index, each part keeps a list of its active joints of the kinds Workspace:UnjoinFromOutsiders takes out
//! ([`Joints::attached`]: the rigid JointInstances), in the order a client keeps it (Studio 0.748, through UnjoinFromOutsiders'
//! order: [`refresh_attached`], [`taken_up`]). A Parent write pays what a client spends taking joints out of those lists
//! ([`left_every_world`]; on a move between worlds too: [`relist_moved`]).
//!
//! A legacy Motor turns by its CurrentAngle toward its DesiredAngle ([`legacy_angle`], [`step_motors`]). Each part's list of all its
//! active joints ([`Joints::listed`]) answers world/parts.rs (GetJoints, GetConnectedParts, JointInstance.Active, BreakJoints).
//! An AnimationConstraint with IsKinematic on is a rigid joint of its own kind between its attachments' parts, posed by its
//! Transform as a Motor6D, and a RigidConstraint one whose Transform is the identity, an attachment on an animated Bone (or under
//! one) where the animation puts it ([`attached_parts`]: what places them when;
//! both in each part's list of all its joints, an AnimationConstraint that is not kinematic too, linking nothing). Not modelled:
//! the other constraints (solver-driven, nothing is simulated).

use std::{cell::RefCell, rc::Rc};

use glam::Affine3A;
use rustc_hash::{FxHashMap, FxHashSet};

use super::frame;
use crate::{ClassId, Engine, Hooks, InstanceId, NameId, Reflection, State, instance as core, value::Value};

#[doc(hidden)]
pub mod listed {
    pub use r_engine_engine::world::joints::listed::*;
    #[doc(hidden)]
    pub mod in_physics;
    #[allow(unused_imports)]
    pub(crate) use crate::world::joints::listed::in_physics::{kind, return_order};
    #[allow(unused_imports)]
    pub(crate) use r_engine_kinds::world::joints::listed::in_kinds::Ends;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::dom::in_base::InstanceId;
    #[allow(unused_imports)]
    pub(crate) use r_engine_base::reflection::Reflection;
    #[allow(unused_imports)]
    pub(crate) use r_engine_engine::world::joints::in_engine::Setup;
    #[allow(unused_imports)]
    pub(crate) use r_engine_engine::in_engine::State;
}
#[doc(hidden)]
pub mod mechanism;
#[doc(hidden)]
pub mod unread;
pub use mechanism::shown_root;

#[doc(hidden)]
pub use r_engine_kinds::world::joints::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::joints::in_engine;
pub(crate) mod in_physics;
use in_kinds::{
    Body, Centre, Hang, KEEPING, Kind, Later, Memo, Moving, PairLinks, STEPS, clean_flip, counted, inverse, keeping, motor_transform, pair_key,
    pair_order, step, turn_z,
};
pub use in_kinds::Point;
#[doc(hidden)]
pub use in_kinds::{Indexed, PartJoints, SiblingOrder};
pub(crate) use in_engine::{
    grid_root, is_anchored, link_count, mass_centre, root_first,
};
use in_engine::{
    Assemblies, Assembly, Component, KeptRoots, Setup, TakenOut, across_edge, alive, anchored,
    assemblies_of, attached_parts, attachments, centre_from_joint_frames, cframe_of, component, derive_weld,
    drop_flipped, edges, ensure_scanned, hung, index_joint, is_part, is_rigid_constraint, joint_home, kinematic,
    link_in, linked_pair, list_logged, listed_now, members, note_turning, order_from, parts_of, reference,
    refresh_attached, refresh_centres, reindex, relink, root_priority, root_rank, scan_and_take, setup_of,
    sibling_order, take_homes, tree_path, untrack_attachments, untrack_carriers, walk_component, weld_valid,
    world_of,
};
pub use in_engine::{Joints, assembly_parts, made_in_place, root_part, stored};
use crate::world::joints::in_physics::JointsInPhysics as _;
use crate::world::joints::in_physics::TakenOutInPhysics as _;

/// How many parts' walks a component keeps for its AssemblyMass reads ([`Memo::bodies`])
const KEPT_BODIES: usize = 8;

/// A component's parts in the order a walk from `start` takes them up ([`order_from`]), each with the part that took it up (its index)
/// and by which joint (none for `start`), not going past `stop` (a part already taken up elsewhere: none for a whole component).
fn walk_order(links: &FxHashMap<InstanceId, Vec<(InstanceId, InstanceId)>>, start: InstanceId, stop: Option<InstanceId>) -> Vec<(InstanceId, u32, Option<InstanceId>)> {
    let mut order = vec![(start, 0, None)];
    let mut seen: FxHashSet<InstanceId> = FxHashSet::default();
    seen.insert(start);
    seen.extend(stop);
    let mut index = 0;
    while index < order.len() {
        step();
        for &(joint, other) in links.get(&order[index].0).map(Vec::as_slice).unwrap_or_default() {
            if seen.insert(other) {
                order.push((other, index as u32, Some(joint)));
            }
        }
        index += 1;
    }
    order
}

/// What a property written to a part means to its kept component ([`Joints::watch`])
#[doc(hidden)]
pub use r_engine_kinds::world::joints::watch;

/// Which part keeps its CFrame when an assembly settles.
#[derive(Clone, Copy)]
enum Anchor {
    Root,
    /// The node at this index was moved from this CFrame: the root moves as it moved, and it ends where the joints put it from
    /// there, up to a float step from where it was written (Studio 0.751: tools/parity/probes/weld_places_kept.luau)
    Moved(usize, Affine3A),
}

/// A count of [`Joints`] raised for some work and lowered when this drops, so a panic in the work (lua/raw.rs guard turns an engine
/// panic into an error a script can catch) leaves it as it was: [`Joints::quiet`] left raised made every later CFrame and joint
/// write the assembly code's own (ignored) and stopped Parent writes linking, [`Joints::placing`] made every CFrame write count as
/// the assembly code's placing. It holds the state the caller holds, no borrow of its own.
#[doc(hidden)]
pub struct Raised<'a> {
    #[doc(hidden)]
    pub state: &'a mut State,
    count: fn(&mut Joints) -> &mut u32,
}

impl<'a> Raised<'a> {
    #[doc(hidden)]
    pub fn new(state: &'a mut State, count: fn(&mut Joints) -> &mut u32) -> Self {
        *count(&mut state.joints) += 1;
        Raised { state, count }
    }
}

impl Drop for Raised<'_> {
    fn drop(&mut self) {
        let count = (self.count)(&mut self.state.joints);
        *count = count.saturating_sub(1);
    }
}

impl std::ops::Deref for Raised<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.state
    }
}

impl std::ops::DerefMut for Raised<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.state
    }
}

/// Raises `Joints::placing` for a whole [`settle_with_skip`] pass and ensures `placing_skip_part` is cleared even on panic.
#[doc(hidden)]
pub struct PlacingGuard<'a> {
    #[doc(hidden)]
    pub state: &'a mut State,
}

impl<'a> PlacingGuard<'a> {
    fn new(state: &'a mut State) -> Self {
        state.joints.placing += 1;
        PlacingGuard { state }
    }
}

impl Drop for PlacingGuard<'_> {
    fn drop(&mut self) {
        self.state.joints.placing_skip_part = None;
        self.state.joints.placing = self.state.joints.placing.saturating_sub(1);
    }
}

impl std::ops::Deref for PlacingGuard<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.state
    }
}

impl std::ops::DerefMut for PlacingGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.state
    }
}

/// [`bulk_moves`] raised for a BulkMoveTo call (world/mod.rs) and lowered when this drops, a panic in the moves included: left raised,
/// no CFrame write would pay for the joints between assemblies ([`crate::cost::JOINT_ACROSS`]). It holds no borrow while the moves
/// run, and takes the state's when it drops (none is held then; when one still is, the count stays).
pub struct BulkMoving<'a>(&'a RefCell<State>);

/// Raises [`bulk_moves`] until the returned guard drops.
pub fn bulk_moving(state: &RefCell<State>) -> BulkMoving<'_> {
    bulk_moves(&mut state.borrow_mut(), true);
    BulkMoving(state)
}

impl Drop for BulkMoving<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.try_borrow_mut() {
            bulk_moves(&mut state, false);
        } else {
            // (a borrow still held would leave the count raised and no later CFrame write paying for the joints between assemblies:
            // never so today)
            debug_assert!(std::thread::panicking(), "BulkMoveTo's count stays raised: the state is still borrowed");
        }
    }
}

/// An instance was freed: a joint leaves its parts' lists (and, when it linked them, their kept component, which splits when nothing
/// else links its sides: [`Joints::unlink`]), and a part's list goes, its joints' other parts to be worked out again ([`relink`]).
#[doc(hidden)]
pub fn forget(state: &mut State, id: InstanceId) {
    let joints = &mut state.joints;
    if let Some(old) = joints.indexed.remove(&id) {
        joints.unindex(id, &old, true);
    }
    if let Some(list) = joints.by_part.remove(&id) {
        joints.relinks.extend(list.slots.iter().flatten());
        joints.drop_component(id);
    }
    joints.detach(id);
    for joint in joints.attached.remove(&id).unwrap_or_default() {
        joints.detach(joint);
    }
    joints.detach_listed(id);
    for joint in joints.listed.remove(&id).unwrap_or_default() {
        joints.detach_listed(joint);
    }
    joints.single_count.remove(&id);
    joints.left.remove(&id);
    if let Some(slot) = joints.transformed.get_mut(id.index as usize) {
        *slot = 0;
    }
    if let Some(slot) = joints.pending_mark.get_mut(id.index as usize) {
        *slot = 0;
    }
    joints.turning.remove(&id);
    joints.unread.freed(id);
    if !joints.attachments_of.is_empty() {
        if let Some(was) = joints.attachments_of.remove(&id) {
            untrack_attachments(joints, id, was);
        }
        // (a freed attachment's joints name nothing there now: reference filters it out)
        joints.by_attachment.remove(&id);
    }
    if !joints.carriers_of.is_empty() {
        if let Some(was) = joints.carriers_of.remove(&id) {
            untrack_carriers(joints, id, &was);
        }
        joints.by_carrier.remove(&id);
    }
}

/// [`across`] for an attached joint: its attachments' CFrames its C0 and C1, its Transform (the identity while it places its parts
/// at rest: [`kinematic_changed`]), Attachment0's part its Part0.
fn attached_across(state: &State, setup: &Setup, joint: InstanceId, from: InstanceId) -> Affine3A {
    let [c0, c1] = attachments(state, setup, joint).map(|attachment| attachment.map_or(Affine3A::IDENTITY, |attachment| hung(state, setup, attachment)));
    let transform = if state.joints.resting == Some(joint) { Affine3A::IDENTITY } else { frame::affine_of(state.dom.raw_get(joint, setup.transform)) };
    if attached_parts(state, setup, joint)[0] == Some(from) {
        c0 * transform * inverse(&c1)
    } else if is_rigid_constraint(state, setup, joint) {
        backward(&c0, &c1)
    } else {
        inverse(&(c0 * transform * inverse(&c1)))
    }
}

/// Whether a joint of `class` has a Transform that poses it: a Motor6D, an AnimationConstraint.
fn transformed_class(reflection: &Reflection, setup: &Setup, class: ClassId) -> bool {
    setup.kind(class) == Kind::Attached || setup.motor6d.is_some_and(|motor| reflection.class(class).is_a(motor))
}

/// A Bone or an Attachment that attached joints' attachments hang from changed ([`track_carriers`]): a Bone's Transform or its or an
/// Attachment's CFrame (`placed`: the joints place their parts with the simulation step), or its parent (the joints are re-pointed to
/// the part the chain hangs from now, placing at once), as a change to the attachments themselves does ([`attachment_changed`]).
#[doc(hidden)]
pub fn carrier_changed(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, carrier: InstanceId, placed: bool) {
    let Some(joints) = state.joints.by_carrier.get(&carrier).cloned() else { return };
    for joint in joints {
        if !alive(state, joint) || setup.kind(state.dom.at(joint).class) != Kind::Attached {
            continue;
        }
        if placed {
            transform_written(state, setup, joint);
        } else if let Some(name) = setup.attachment0 {
            changed(state, reflection, hooks, joint, name, None);
        }
    }
}

/// An attachment some attached joint names changed: its CFrame (`placed`: the joints place their parts with the simulation step, as a
/// Transform write does) or its parent (the joints are re-pointed to the part it is under now, placing at once).
#[doc(hidden)]
pub fn attachment_changed(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, attachment: InstanceId, placed: bool) {
    let Some(joints) = state.joints.by_attachment.get(&attachment).cloned() else { return };
    for joint in joints {
        if !alive(state, joint) {
            continue;
        }
        if matches!(setup.kind(state.dom.at(joint).class), Kind::Solver(_)) {
            if !placed {
                index_joint(state, reflection, setup, joint);
                refresh_attached(state, reflection, setup, joint, None);
            }
        } else if placed {
            transform_written(state, setup, joint);
        } else if let Some(name) = setup.attachment0 {
            changed(state, reflection, hooks, joint, name, None);
        }
    }
}

/// A joint's Transform (or what places it with its Transform) changed: its parts are placed with the next simulation step
/// ([`step_transforms`]), until then not where it puts them.
fn transform_written(state: &mut State, setup: &Setup, joint: InstanceId) {
    state.joints.push_pending(joint);
    if state.joints.components.is_empty() {
        return;
    }
    let parts = match state.joints.indexed.get(&joint) {
        Some(entry) => entry.parts,
        None => parts_of(state, setup, joint),
    };
    for part in parts.into_iter().flatten() {
        if let Some(found) = state.joints.components.get(&part) {
            found.settled.set(false);
        }
    }
}

/// Whether the joint index holds together (tests), once it took the homes the dom logged: each indexed joint at its place in its
/// live parts' lists (one place when it names one part as both), marked there as in a world exactly when it has a home, each
/// list holding each of its joints once, as many as it counts, and none empty.
/// And each place marked as linking exactly when its joint links the part now ([`link_in`]), the walks taking up those, in order;
/// each kept component holding the parts linked to each of its parts; each joint in its parts' lists of active joints exactly
/// while it is active ([`refresh_attached`]).
#[doc(hidden)]
pub fn check_index(state: &mut State, reflection: &Reflection) -> Result<(), String> {
    let Some(setup) = state.joints.setup.clone() else { return Ok(()) };
    let _ = take_homes(state, reflection, &setup, None);
    list_logged(state, reflection, &setup, None);
    for (&part, list) in &state.joints.by_part {
        let world = if alive(state, part) { world_of(state, reflection, &setup, part) } else { None };
        for (place, slot) in list.slots.iter().enumerate() {
            let linking = slot.is_some_and(|joint| world.is_some_and(|world| link_in(state, reflection, &setup, joint, part, world).is_some()));
            if list.is_linking(place) != linking {
                return Err(format!("{part:?} marks {slot:?} at {place} as linking: {}, where it does: {linking}", list.is_linking(place)));
            }
        }
        let walked: Vec<InstanceId> = list.linking().collect();
        let want: Vec<InstanceId> = list.slots.iter().enumerate().filter(|&(place, _)| list.is_linking(place)).filter_map(|(_, slot)| *slot).collect();
        if walked != want || list.linking != want.len() || list.homed != list.homed().count() {
            return Err(format!("{part:?}'s walk takes up {walked:?} where its linking joints are {want:?} (counted {}, {} in a world)", list.linking, list.homed));
        }
    }
    // (each joint that links two parts is listed under their pair by its order, and the pairs hold nothing else)
    let mut linking = 0usize;
    for (&joint, entry) in &state.joints.indexed {
        let Some(pair) = linked_pair(&state.joints, joint) else { continue };
        linking += 1;
        let order = pair_order(entry);
        let there = match state.joints.pairs.get(&pair_key(pair)) {
            Some(PairLinks::One(was, other)) => *was == order && *other == joint,
            Some(PairLinks::Many(many)) => many.len() > 1 && many.get(&order) == Some(&joint),
            None => false,
        };
        if !there {
            return Err(format!("{joint:?} links {pair:?} but is not listed under the pair by its order {order}"));
        }
    }
    let held: usize = state.joints.pairs.values().map(|links| match links {
        PairLinks::One(..) => 1,
        PairLinks::Many(many) => many.len(),
    }).sum();
    if held != linking {
        return Err(format!("the pairs list {held} joints where {linking} link two parts"));
    }
    let mut checked: Vec<*const Component> = Vec::new();
    let components: Vec<(InstanceId, Rc<Component>)> = state.joints.components.iter().map(|(&part, found)| (part, found.clone())).collect();
    for (part, found) in components {
        if checked.contains(&Rc::as_ptr(&found)) {
            continue;
        }
        checked.push(Rc::as_ptr(&found));
        let mut seen: FxHashSet<InstanceId> = FxHashSet::default();
        let mut queue = vec![part];
        seen.insert(part);
        while let Some(at) = queue.pop() {
            for (_, other) in edges(state, reflection, &setup, at) {
                if seen.insert(other) {
                    queue.push(other);
                }
            }
        }
        let kept: FxHashSet<InstanceId> = found.parts().into_iter().collect();
        if seen != kept || kept.len() < 2 {
            return Err(format!("{part:?}'s kept component holds {} parts where {} are linked to it", kept.len(), seen.len()));
        }
        // (the links each part keeps are the ones a walk takes up, in order; each part is kept with it; its anchored parts)
        for &at in &kept {
            let walked = edges(state, reflection, &setup, at);
            if found.links.borrow().get(&at) != Some(&walked) {
                return Err(format!("{at:?}'s kept links are {:?} where a walk takes up {walked:?}", found.links.borrow().get(&at)));
            }
            if !state.joints.components.get(&at).is_some_and(|other| Rc::ptr_eq(other, &found)) {
                return Err(format!("{at:?} is in {part:?}'s kept component, which is not kept for it"));
            }
        }
        let anchored_now: FxHashSet<InstanceId> = kept.iter().copied().filter(|&at| anchored(state, &setup, at)).collect();
        if *found.anchored.borrow() != anchored_now {
            return Err(format!("{part:?}'s kept component counts {} anchored parts where {} are", found.anchored.borrow().len(), anchored_now.len()));
        }
        // (its root, when kept without its tree, and whether every part is where its joints put it, against a fresh walk's tree)
        let fresh = walk_component(state, reflection, &setup, part).expect("linked");
        let tree = assemblies_of(state, reflection, &setup, &fresh, part, None, false);
        if let Some(root) = found.single_root()
            && (tree.list.len() != 1 || tree.list[0].nodes[0].part != root)
        {
            return Err(format!("{part:?}'s kept component has root {root:?} where a walk's tree has {:?}", tree.list.iter().map(|assembly| assembly.nodes[0].part).collect::<Vec<_>>()));
        }
        // (the assemblies kept through link changes: each part's root and its assembly's size, as the walk's tree has them)
        if let Some(roots) = found.roots.borrow().as_ref() {
            for &at in &kept {
                let want = tree.of(at).map(|(assembly, ..)| (assembly.nodes[0].part, assembly.nodes.len()));
                let have = roots.root(at).zip(roots.size(at));
                if have != want {
                    return Err(format!("{at:?}'s kept roots give its root and assembly size as {have:?} where a walk's tree has {want:?}"));
                }
            }
        }
        if found.settled.get() {
            for assembly in &tree.list {
                let places = placed_from(state, &setup, assembly, cframe_of(state, &setup, assembly.nodes[0].part));
                for (index, node) in assembly.nodes.iter().enumerate().skip(1) {
                    if cframe_of(state, &setup, node.part) != places[index] {
                        let (current, target) = (cframe_of(state, &setup, node.part), places[index]);
                        return Err(format!(
                            "{part:?}'s kept component is settled, but {:?} is not where its joints put it (node {index} of {}, root {:?} anchored {}, {} assemblies; at {:?} where {:?})",
                            node.part,
                            assembly.nodes.len(),
                            assembly.nodes[0].part,
                            anchored(state, &setup, assembly.nodes[0].part),
                            tree.list.len(),
                            current.translation,
                            target.translation
                        ));
                    }
                }
            }
        }
    }
    // (once the index looked at the place, each rigid joint in a world or JointsService that names a live part is indexed: none
    // made since without a Parent write is left out, made_in_place)
    if state.joints.scanned {
        for slot in 0..state.dom.slot_count() as u32 {
            let Some(joint) = state.dom.id_at_slot(slot) else { continue };
            if setup.kind(state.dom.at(joint).class) != Kind::Other && joint_home(state, joint).is_some() && parts_of(state, &setup, joint).iter().any(Option::is_some) && !state.joints.indexed.contains_key(&joint) {
                return Err(format!("{joint:?} is in a world and names a part, but is not indexed"));
            }
        }
    }
    // (each joint active exactly when it is in its parts' lists of active joints, at its places there: no active joint is missed)
    for &joint in state.joints.indexed.keys() {
        let active = active_parts(state, reflection, &setup, joint, None);
        let listed = state.joints.attached_parts.get(&joint).map(|places| places.map(|(part, _)| part));
        if active != listed {
            return Err(format!("{joint:?} is active between {active:?} but listed under {listed:?}"));
        }
        for &(part, place) in state.joints.attached_parts.get(&joint).into_iter().flatten() {
            if state.joints.attached.get(&part).and_then(|list| list.get(place as usize)) != Some(&joint) {
                return Err(format!("{joint:?} is not at its place {place} in {part:?}'s list of active joints"));
            }
        }
    }
    let listed: usize = state.joints.attached.values().map(Vec::len).sum();
    if listed != 2 * state.joints.attached_parts.len() {
        return Err(format!("the lists of active joints hold {listed} places for {} joints", state.joints.attached_parts.len()));
    }
    // (and so for the lists of every kind: [`Joints::listed`])
    for &joint in state.joints.indexed.keys() {
        let active = listed_now(state, reflection, &setup, joint, None);
        let listed = state.joints.listed_parts.get(&joint).map(|places| places.map(|(part, _)| part));
        if active != listed {
            return Err(format!("{joint:?} is active between {active:?} but in GetJoints' lists under {listed:?}"));
        }
        for &(part, place) in state.joints.listed_parts.get(&joint).into_iter().flatten() {
            if state.joints.listed.get(&part).and_then(|list| list.get(place as usize)) != Some(&joint) {
                return Err(format!("{joint:?} is not at its place {place} in {part:?}'s list of joints"));
            }
        }
    }
    let listed: usize = state.joints.listed.values().map(Vec::len).sum();
    if listed + state.joints.single_count.values().sum::<usize>() != 2 * state.joints.listed_parts.len() {
        return Err(format!("GetJoints' lists hold {listed} places for {} joints", state.joints.listed_parts.len()));
    }
    // (each part's one-ended constraints fill the front of its list, as many as it counts, and none sits past them: a missed swap in
    // listed.rs would show only as a reordered GetJoints)
    for (&part, list) in &state.joints.listed {
        let front = state.joints.single_count.get(&part).copied().unwrap_or(0);
        if front > list.len() {
            return Err(format!("{part:?} counts {front} one-ended constraints in a list of {}", list.len()));
        }
        for (place, joint) in list.iter().enumerate() {
            let single = state.joints.listed_parts.get(joint).is_some_and(|[(a, _), (b, _)]| a == b);
            if single != (place < front) {
                return Err(format!("{joint:?} at {place} in {part:?}'s list of joints is one-ended: {single}, where its first {front} are"));
            }
        }
    }
    if let Some(part) = state.joints.single_count.keys().find(|part| !state.joints.listed.contains_key(part)) {
        return Err(format!("{part:?} counts one-ended constraints but has no list of joints"));
    }
    let joints = &state.joints;
    for (&joint, entry) in &joints.indexed {
        for side in 0..2 {
            let Some(part) = entry.parts[side] else { continue };
            match joints.by_part.get(&part) {
                Some(list) if list.slots.get(entry.places[side] as usize).copied().flatten() == Some(joint) => {}
                None if !alive(state, part) => {}
                _ => return Err(format!("{joint:?} is not at its place {} under {part:?}", entry.places[side])),
            }
        }
    }
    for (&part, list) in &joints.by_part {
        let listed: Vec<InstanceId> = list.iter().collect();
        let distinct: FxHashSet<InstanceId> = listed.iter().copied().collect();
        if listed.is_empty() || listed.len() != list.live || distinct.len() != listed.len() {
            return Err(format!("{part:?} lists {} joints ({} distinct) where it counts {}", listed.len(), distinct.len(), list.live));
        }
        if let Some(joint) = listed.iter().find(|joint| !joints.indexed.get(joint).is_some_and(|entry| entry.parts.contains(&Some(part)))) {
            return Err(format!("{part:?} lists {joint:?}, which is not indexed under it"));
        }
        for (place, slot) in list.slots.iter().enumerate() {
            let homed = slot.is_some_and(|joint| joint_home(state, joint).is_some());
            if list.is_homed(place) != homed {
                return Err(format!("{part:?} marks {slot:?} at {place} as in a world: {}, where it is: {homed}", list.is_homed(place)));
            }
        }
        let walked: Vec<InstanceId> = list.homed().collect();
        let homed: Vec<InstanceId> = listed.iter().copied().filter(|&joint| joint_home(state, joint).is_some()).collect();
        if walked != homed {
            return Err(format!("{part:?}'s walk takes up {walked:?} where its joints in a world are {homed:?}"));
        }
    }
    Ok(())
}

/// The parts of `joint` while it is active ([`Kind::unjoined`], Enabled, naming two different parts in one WorldRoot, and itself
/// in that WorldRoot or in JointsService with the parts in the Workspace, as [`edges`] reads a link: [`homed_in`]), None while it
/// is not. While a subtree moves, its instances count as `moving` says.
#[doc(hidden)]
fn active_parts(state: &State, reflection: &Reflection, setup: &Setup, joint: InstanceId, moving: Option<&Moving>) -> Option<[InstanceId; 2]> {
    let kind = setup.kind(state.dom.get(joint)?.class);
    if !kind.unjoined() {
        return None;
    }
    listed_now(state, reflection, setup, joint, moving)
}

/// The joints that link `part` to another part now, in the order they were indexed under it, each with that part and when it named
/// `part` ([`Indexed::named`]: a later naming, a newer link): what the spatial grid's units are joined by (world/broadphase.rs).
pub(crate) fn part_links(state: &State, part: InstanceId) -> Vec<(InstanceId, InstanceId, u64)> {
    let joints = &state.joints;
    let Some(list) = joints.by_part.get(&part) else { return Vec::new() };
    if list.linking == 0 {
        return Vec::new();
    }
    list.linking()
        .filter_map(|joint| {
            let entry = joints.indexed.get(&joint)?;
            let [Some(first), Some(second)] = entry.parts else { return None };
            let (other, side) = if first == part { (second, 0) } else { (first, 1) };
            (other != part).then_some((joint, other, entry.named[side]))
        })
        .collect()
}

/// Readies the joints' index for reads (the joints made before anything needed it), as an assembly read does (world/broadphase.rs).
#[doc(hidden)]
pub fn ready(state: &mut State, reflection: &Reflection) {
    if let Some(setup) = setup_of(state) {
        ensure_scanned(state, reflection, &setup);
    }
}

/// Whether a joint links `a` and `b` to each other now (world/broadphase.rs: a link between them that ended splits nothing)
pub(crate) fn pair_linked(state: &State, a: InstanceId, b: InstanceId) -> bool {
    state.joints.pairs.contains_key(&pair_key([a, b]))
}

/// Whether the kept component of `part` kept its parts' roots through the link changes since its last tree ([`KeptRoots`]: each change
/// left every part's path from its root as it was, but for a side split off or hung from a part): world/broadphase.rs trusts a split's
/// pieces then, where the changes could otherwise have moved parts between its anchored parts' assemblies.
pub(crate) fn roots_kept(state: &State, part: InstanceId) -> bool {
    state.joints.components.get(&part).is_some_and(|found| found.roots.borrow().is_some())
}

/// How many anchored parts the kept component of `part` holds, if one is kept (world/broadphase.rs: with more than one, an assembly's
/// parts can be claimed by another anchored part when links change)
pub(crate) fn component_anchored(state: &State, part: InstanceId) -> Option<usize> {
    state.joints.components.get(&part).map(|found| found.anchored.borrow().len())
}

/// One of a part's joints as world/parts.rs reads them ([`part_joints`]).
#[doc(hidden)]
pub struct JointEntry {
    #[doc(hidden)]
    pub joint: InstanceId,
    /// The part it joins the part to
    #[doc(hidden)]
    pub other: InstanceId,
    #[doc(hidden)]
    pub weld_constraint: bool,
    /// A RigidConstraint (BreakJoints leaves it)
    #[doc(hidden)]
    pub rigid_constraint: bool,
    #[doc(hidden)]
    pub solver_or_rotate: bool,
    /// Whether it links its parts: all but an AnimationConstraint that is not kinematic, which GetJoints lists and the walks pass by
    #[doc(hidden)]
    pub links: bool,
}

/// The part's active joints in client order ([`Joints::listed`]). In a playing session, with physics on or off, the list holds its
/// constraints and Rotate joints too, the one-ended constraints first; an edit session's holds the rigid kinds alone.
#[doc(hidden)]
pub fn part_joints(state: &mut State, reflection: &Reflection, part: InstanceId) -> Vec<JointEntry> {
    let Some(setup) = setup_of(state) else { return Vec::new() };
    ensure_scanned(state, reflection, &setup);
    state.joints.on_part(part).iter()
        .filter_map(|&joint| {
            let [(part0, _), (part1, _)] = *state.joints.listed_parts.get(&joint)?;
            let class = state.dom.at(joint).class;
            let kind = setup.kind(class);
            Some(JointEntry {
                joint,
                other: if part0 == part { part1 } else { part0 },
                weld_constraint: kind == Kind::WeldConstraint,
                rigid_constraint: Some(class) == setup.rigid_constraint,
                solver_or_rotate: matches!(kind, Kind::Solver(_) | Kind::Rotate),
                links: kind.rigid() && (kind != Kind::Attached || kinematic(state, &setup, joint)),
            })
        })
        .collect()
}

/// How many joints were ever put in their parts' lists: the same count, no joint has come since.
#[doc(hidden)]
pub fn listings(state: &mut State, reflection: &Reflection) -> u64 {
    if let Some(setup) = setup_of(state) {
        ensure_scanned(state, reflection, &setup);
    }
    state.joints.listings
}

/// Attachment:GetConstraints keeps disabled constraints and appends a reattached one (Studio 0.751:
/// tools/parity/probes/studio_joint_membership.luau).
#[doc(hidden)]
pub fn naming_attachment(state: &mut State, reflection: &Reflection, attachment: InstanceId, game: InstanceId) -> Vec<InstanceId> {
    let Some(setup) = setup_of(state) else { return Vec::new() };
    ensure_scanned(state, reflection, &setup);
    state.joints.naming(attachment).iter().copied()
        .filter(|&joint| state.dom.get(joint).is_some() && state.dom.is_descendant_of(joint, game)).collect()
}

/// The parts a joint names in GetJoints, after processing pending hierarchy changes.
#[doc(hidden)]
pub fn listed_pair(state: &mut State, reflection: &Reflection, joint: InstanceId) -> Option<[InstanceId; 2]> {
    let setup = setup_of(state)?;
    ensure_scanned(state, reflection, &setup);
    state.joints.listed_parts.get(&joint).map(|places| places.map(|(part, _)| part))
}

/// How `part` ranks as an assembly's root (world/parts.rs): anchored first, then [`root_rank`]'s (not Massless, RootPriority, size
/// score); the size score as its bits' order (a NaN last).
#[doc(hidden)]
pub fn part_rank(state: &State, reflection: &Reflection, part: InstanceId) -> (bool, bool, i64, f32) {
    let Some(setup) = state.joints.setup.as_ref() else { return (false, true, 0, 0.0) };
    let (heavy, priority, score) = root_rank(state, reflection, setup, part);
    (anchored(state, setup, part), heavy, priority, if score.is_nan() { f32::NEG_INFINITY } else { score })
}

/// The steps this thread's walks have taken so far ([`step`]).
#[doc(hidden)]
pub fn steps() -> u64 {
    STEPS.with(std::cell::Cell::get)
}

/// Turns keeping components on or off for this thread's engines ([`keeping`]).
#[doc(hidden)]
pub fn set_keeping(on: bool) {
    KEEPING.with(|keeping| keeping.set(on));
}

/// Every part rigidly linked to `part` now (the part itself first, then as a walk from it finds them), anchored ones included,
/// kept with its component.
pub fn linked_parts(state: &mut State, reflection: &Reflection, part: InstanceId) -> Rc<[InstanceId]> {
    let Some(setup) = setup_of(state) else {
        return Rc::from([part]);
    };
    ensure_scanned(state, reflection, &setup);
    let Some(found) = component(state, reflection, &setup, part) else {
        return Rc::from([part]);
    };
    if let Some(order) = found.memo.borrow().linked.get(&part).cloned() {
        return order;
    }
    let order: Rc<[InstanceId]> = order_from(&found, part).into();
    found.memo.borrow_mut().linked.insert(part, order.clone());
    order
}

/// Result of [`linked_parts_and_anchored_ready`]: avoids allocating an `Rc` for parts with no rigid links, and surfaces whether
/// the component contains any anchored part without scanning every member.
#[doc(hidden)]
pub enum Linked {
    Alone(InstanceId),
    Component(Rc<[InstanceId]>, bool),
}

impl Linked {
    #[inline]
    #[doc(hidden)]
    pub fn as_slice(&self) -> &[InstanceId] {
        match self {
            Linked::Alone(part) => std::slice::from_ref(part),
            Linked::Component(parts, _) => parts,
        }
    }

    #[inline]
    #[doc(hidden)]
    pub fn has_anchored(&self) -> bool {
        match self {
            Linked::Alone(_) => false,
            Linked::Component(_, anchored) => *anchored,
        }
    }
}

/// [`linked_parts`] paired with whether the component holds any anchored part (`gravity::step`), assuming [`ready`] was already
/// called since the last hierarchy/joint mutation.
#[doc(hidden)]
pub fn linked_parts_and_anchored_ready(state: &mut State, reflection: &Reflection, part: InstanceId) -> Linked {
    if state.joints.created == 0 {
        return Linked::Alone(part);
    }
    if state.joints.by_part.get(&part).is_none_or(|list| list.linking == 0) {
        debug_assert!(!state.joints.components.contains_key(&part), "unlinked part kept in joints.components");
        return Linked::Alone(part);
    }
    let Some(setup) = setup_of(state) else {
        return Linked::Alone(part);
    };
    let Some(found) = component(state, reflection, &setup, part) else {
        return Linked::Alone(part);
    };
    let has_anchored = !found.anchored.borrow().is_empty();
    if let Some(order) = found.memo.borrow().linked.get(&part).cloned() {
        return Linked::Component(order, has_anchored);
    }
    let order: Rc<[InstanceId]> = order_from(&found, part).into();
    found.memo.borrow_mut().linked.insert(part, order.clone());
    Linked::Component(order, has_anchored)
}

/// AssemblyMass and AssemblyCenterOfMass of `part`, as a client reads them (Studio 0.747, client and server,
/// tools/parity/probes/assembly_mass.luau): over the parts of its assembly ([`members`]; two anchored parts welded together are two
/// assemblies), each counted at its mass but a Massless one other than the root, both added up the joints' tree to the root
/// ([`centre_from_joint_frames`]), so every part of the assembly reads the same; the mass is inf when the assembly holds an anchored part, from the
/// Anchored write on, and the centre still its parts'. A part linked to no other is an assembly of its own in a world (inf when
/// anchored) and none outside every world, where it reads its own mass and position, anchored or not; it is its own root either
/// way, so its Massless counts for nothing. `point` gives each part's position and mass (world/gravity.rs part_point). Kept with
/// its component: the mass until a part's mass changes, the centre while no part of it is placed; a move works out again the
/// centres read since the last one ([`refresh_centres`]), as a client's centre read after a move costs the same at any size.
/// `centre`: whether the centre is asked for (a mass alone is answered while only the parts moved). The first such read after a
/// link change pays for working the body out again, as a client's does ([`pay_body`]).
pub fn assembly_body(state: &mut State, reflection: &Reflection, part: InstanceId, centre: bool, point: impl Fn(&State, InstanceId) -> Point) -> (f32, glam::Vec3) {
    let found = body_component(state, reflection, part);
    pay_body(state, part, found.as_ref().map(|(_, found)| &**found), centre);
    let Some((setup, found)) = found else {
        let (at, mass, _) = point(state, part);
        let fixed = state.joints.setup.as_ref().is_some_and(|setup| anchored(state, setup, part) && world_of(state, reflection, setup, part).is_some());
        return (if fixed { f32::INFINITY } else { mass }, at);
    };
    let (mass, at, _) = kept_body(state, reflection, &setup, &found, part, centre, centre, &point);
    (mass, at)
}

#[doc(hidden)]
pub fn body_component(state: &mut State, reflection: &Reflection, part: InstanceId) -> Option<(Rc<Setup>, Rc<Component>)> {
    let setup = setup_of(state)?;
    ensure_scanned(state, reflection, &setup);
    component(state, reflection, &setup, part).map(|found| (setup, found))
}

/// The mass, centre of mass and the centre's offset from the root of the assembly `part` is in ([`assembly_body`]), from `found`'s
/// memo, or worked out and kept for each part of the assembly. `centre`: whether the centre is wanted (a kept mass answers alone
/// otherwise, the centre and offset zero); `read`: whether a script read it, so a move works it out again ([`refresh_centres`]).
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn kept_body(
    state: &mut State, reflection: &Reflection, setup: &Setup, found: &Component, part: InstanceId, centre: bool, read: bool,
    point: &impl Fn(&State, InstanceId) -> Point,
) -> (f32, glam::Vec3, glam::Vec3) {
    let free = found.anchored.borrow().is_empty();
    // (an assembly with an anchored part is immovable: a client keeps its mass inf through every link change, and so walks nothing)
    if !centre && !free {
        return (f32::INFINITY, glam::Vec3::ZERO, glam::Vec3::ZERO);
    }
    {
        let mut memo = found.memo.borrow_mut();
        let Memo { mass, centre: centres, placed, bodies, reads, .. } = &mut *memo;
        if let Some(&mass) = mass.get(&part) {
            if !centre {
                return (mass, glam::Vec3::ZERO, glam::Vec3::ZERO);
            }
            if let Some(entry) = centres.get_mut(&part).filter(|entry| entry.placed == *placed) {
                if read && !std::mem::replace(&mut entry.read, true) {
                    reads.push(part);
                }
                return (mass, entry.at, entry.offset);
            }
        }
        // (the root's walk, kept through the link changes since: the masses are added again, nothing walked)
        if !centre && state.mesh_collision.is_none()
            && let Some(root) = found.single_root().or_else(|| found.kept_root(part))
            && let Some(body) = bodies.get_mut(&root)
        {
            let sum = body.mass(|other| (counted(point(state, other), other == root), root_priority(state, setup, other)));
            mass.insert(part, sum);
            return (sum, glam::Vec3::ZERO, glam::Vec3::ZERO);
        }
    }
    let order = members(state, reflection, setup, found, part);
    let root = order[0];
    let mut points = Vec::with_capacity(order.len());
    let rooted = joined_centre(state, reflection, setup, found, &order, |at, mass| points.push((at, mass)));
    let (total, at, offset) = rooted.unwrap_or_else(|| {
        points.extend(order.iter().map(|&other| {
            step();
            let point = point(state, other);
            (point.0, counted(point, other == root))
        }));
        let (total, offset) = mass_centre(state, points.iter().copied());
        (total, points[0].0 + offset, offset)
    });
    // (every assembly of a component that holds an anchored part hangs from one)
    let mass = if free { total } else { f32::INFINITY };
    let centred = rooted.is_none() && order.iter().zip(&points).any(|(&other, &(at, _))| at != glam::Vec3::from(cframe_of(state, setup, other).translation));
    let mut memo = found.memo.borrow_mut();
    memo.centred |= centred;
    let placed = memo.placed;
    let mut listed = false;
    for (&other, &(_, own)) in order.iter().zip(&points) {
        memo.mass.insert(other, mass);
        let old = memo.centre.insert(other, Centre { at, offset, placed, read: read && other == part });
        listed |= other == part && old.is_some_and(|old| old.read);
        memo.masses.insert(other, own);
    }
    if read && !listed {
        memo.reads.push(part);
    }
    // (a free assembly's mass reads keep the walk from its root, whose tree its parts are summed up, for the link changes to come;
    // with physics on the order the parts were let go in counts too, which the walk doesn't hold)
    if free && state.mesh_collision.is_none() {
        let kept = memo.bodies.len();
        match memo.bodies.get_mut(&root) {
            Some(body) => {
                let sum = body.mass(|other| (counted(point(state, other), other == root), root_priority(state, setup, other)));
                debug_assert!(body.parts().eq(order.iter().copied()), "a kept walk takes the assembly up in its order");
                debug_assert_eq!(sum.to_bits(), total.to_bits(), "a kept walk sums the masses as the read does");
            }
            None if kept < KEPT_BODIES => {
                let walk = walk_order(&found.links.borrow(), root, None);
                debug_assert!(walk.iter().map(|&(other, ..)| other).eq(order.iter().copied()), "a walk from the root takes the assembly up in its order");
                let own = order.iter().zip(&points).map(|(&other, &(_, own))| (own, root_priority(state, setup, other))).collect();
                let body = Body::new(walk, own, total);
                memo.bodies.insert(root, body);
            }
            None => {}
        }
    }
    (mass, at, offset)
}

fn tree_for_frames(state: &mut State, reflection: &Reflection, part: InstanceId) -> Option<(Rc<Setup>, Rc<Assemblies>)> {
    let setup = setup_of(state)?;
    ensure_scanned(state, reflection, &setup);
    let found = component(state, reflection, &setup, part)?;
    let tree = assemblies_of(state, reflection, &setup, &found, part, None, true);
    Some((setup, tree))
}

/// Publish kinematic chains in the same parent order as a root write.
/// An offset rounded at the previous world height can differ by a float
/// step after the assembly crosses a power of two (studio_leg_correction).
#[doc(hidden)]
pub fn place_attached(state: &mut State, reflection: &Reflection, parts: &[InstanceId], root: Affine3A,
    mut emit: impl FnMut(Affine3A)) -> bool {
    let Some((setup, tree)) = tree_for_frames(state, reflection, parts[0]) else { return false };
    let Some((assembly, ..)) = tree.of(parts[0]) else { return false };
    if !assembly.nodes.iter().any(|node| node.parent.as_ref().is_some_and(|e| matches!(e.kind, in_kinds::EdgeKind::Attached)))
        || !assembly.nodes.iter().map(|node| node.part).eq(parts.iter().copied()) { return false; }
    let placed = placed_from(state, &setup, assembly, root);
    for i in 0..parts.len() { emit(placed[i]); }
    true
}

/// Visits each member with its parent's index and the child frame relative to that parent.
/// The root is first and has no edge. Siblings follow the order of the parent's joint list.
#[doc(hidden)]
pub fn visit_assembly_edges(
    state: &mut State, reflection: &Reflection, part: InstanceId,
    mut visit: impl FnMut(&State, InstanceId, Option<(usize, Affine3A)>, SiblingOrder),
) {
    if let Some((setup, tree)) = tree_for_frames(state, reflection, part)
        && let Some((assembly, ..)) = tree.of(part)
    {
        for node in &assembly.nodes {
            visit(state, node.part, node.parent_frame(state, &setup), sibling_order(state, &setup, node.part));
        }
    } else {
        visit(state, part, None, SiblingOrder::default());
    }
}

/// The parts of the assembly `part` is in, its root first ([`assembly_parts`]), and its centre of mass's offset from the root
/// ([`assembly_body`]'s, from the memo): what a velocity write converts the assembly's velocity through (world/gravity.rs assign).
/// It pays for nothing, as the write's own price stands; a part linked to no other is its own, its offset zero.
pub fn assembly_frame(state: &mut State, reflection: &Reflection, part: InstanceId, point: impl Fn(&State, InstanceId) -> Point) -> (Rc<[InstanceId]>, glam::Vec3) {
    let Some(setup) = setup_of(state) else { return (Rc::from([part]), glam::Vec3::ZERO) };
    ensure_scanned(state, reflection, &setup);
    let Some(found) = component(state, reflection, &setup, part) else { return (Rc::from([part]), glam::Vec3::ZERO) };
    let (_, _, offset) = kept_body(state, reflection, &setup, &found, part, true, false, &point);
    (members(state, reflection, &setup, &found, part), offset)
}

/// The parts of the assembly `part` is in, its root first ([`assembly_parts`]), and its centre of mass's offset from the root, worked
/// out as [`assembly_body`] works it (the same sum, to the bit) without keeping anything in the component's memo: world/gravity.rs
/// assemblies_changed reads the assemblies a write changed without moving what the reads after it keep or pay.
pub fn assembly_offset(state: &mut State, reflection: &Reflection, part: InstanceId, point: impl Fn(&State, InstanceId) -> Point) -> (Rc<[InstanceId]>, glam::Vec3) {
    let Some(setup) = setup_of(state) else { return (Rc::from([part]), glam::Vec3::ZERO) };
    ensure_scanned(state, reflection, &setup);
    let Some(found) = component(state, reflection, &setup, part) else { return (Rc::from([part]), glam::Vec3::ZERO) };
    let order = members(state, reflection, &setup, &found, part);
    let root = order[0];
    if let Some((_, _, offset)) = joined_centre(state, reflection, &setup, &found, &order, |_, _| {}) {
        return (order, offset);
    }
    let (_, offset) = mass_centre(state, order.iter().map(|&other| {
        let point = point(state, other);
        (point.0, counted(point, other == root))
    }));
    (order, offset)
}

fn joined_centre(
    state: &mut State, reflection: &Reflection, setup: &Setup, found: &Component,
    order: &[InstanceId], member: impl FnMut(glam::Vec3, f32),
) -> Option<(f32, glam::Vec3, glam::Vec3)> {
    if order.len() == 1 { return None; }
    let tree = assemblies_of(state, reflection, setup, found, order[0], None, true);
    let (assembly, ..) = tree.of(order[0])?;
    Some(centre_from_joint_frames(state, setup, assembly, member))
}

/// A move of `part` (world/gravity.rs: the physics step's) ended: its component's centres of mass read since the last move are
/// worked out again ([`refresh_centres`]).
pub fn moved(state: &mut State, part: InstanceId) {
    let (Some(found), Some(setup)) = (state.joints.components.get(&part).cloned(), state.joints.setup.clone()) else { return };
    refresh_centres(state, &setup, &found);
}

/// An assembly read of `part` (AssemblyMass with `centre` false, AssemblyCenterOfMass, ApplyImpulseAtPosition) after a link change
/// of its assembly in this frame pays for working its body out again, as a client's first such read does, once a change (cost.rs
/// BODY_REBUILT_PART, each part of `found`, its component, or the part alone): a client keeps an assembly's mass up as its links
/// change when a part of it is anchored, and works the centre out at the read; when none is, either read works out both.
fn pay_body(state: &mut State, part: InstanceId, found: Option<&Component>, centre: bool) {
    let joints = &mut state.joints;
    if joints.owed.is_empty() || joints.link_frame != Some(state.sched.frame) {
        return;
    }
    let anchored_here = match found {
        Some(found) => !found.anchored.borrow().is_empty(),
        None => joints.setup.as_ref().is_some_and(|setup| state.dom.boolean(part, setup.anchored) == Some(true)),
    };
    if !centre && anchored_here {
        return;
    }
    // (the parts owed that are the part read or in its component: looked for from the smaller of the two, so a read costs the same
    // however many parts the frame's changes owe)
    let owed_here: Vec<InstanceId> = match found {
        Some(found) if found.size() < joints.owed.len() => found.links.borrow().keys().copied().filter(|other| joints.owed.contains(other)).collect(),
        Some(found) => joints.owed.iter().copied().filter(|other| *other == part || found.links.borrow().contains_key(other)).collect(),
        None => joints.owed.contains(&part).then_some(part).into_iter().collect(),
    };
    if owed_here.is_empty() {
        return;
    }
    for other in owed_here {
        joints.owed.remove(&other);
    }
    let work = found.map_or(1, Component::size) as f64 * crate::cost::BODY_REBUILT_PART;
    state.sched.charge(work);
    crate::boundary::add_cost(work);
}

/// How many parts the assembly of `part` holds (1 for one that links to no other), from its kept component.
pub fn assembly_size(state: &mut State, reflection: &Reflection, part: InstanceId) -> usize {
    let Some(setup) = setup_of(state) else { return 1 };
    ensure_scanned(state, reflection, &setup);
    let Some(found) = component(state, reflection, &setup, part) else { return 1 };
    // (one assembly: all of it, with no tree to work out after a link change; of several, as the kept roots count them)
    if found.single_root().is_some() {
        return found.size();
    }
    if found.tree.borrow().is_none()
        && let Some(size) = found.roots.borrow().as_ref().and_then(|roots| roots.size(part))
    {
        return size;
    }
    let tree = assemblies_of(state, reflection, &setup, &found, part, None, false);
    tree.of(part).map_or(1, |(assembly, ..)| assembly.nodes.len())
}

/// BulkMoveTo's moves start (`moving`) or end: meanwhile a moved assembly pays nothing for its joints to other assemblies.
pub fn bulk_moves(state: &mut State, moving: bool) {
    if moving {
        state.joints.bulk += 1;
    } else {
        state.joints.bulk = state.joints.bulk.saturating_sub(1);
        super::broadphase::finish_touch_placement(state);
    }
}

/// A WeldConstraint that links its parts again (switched on, or a part set) keeps the offset it had when they stand nearly as they
/// did, less than 1e-5 studs away on each axis and turned by less than 1e-4 radians, and its part goes back there; otherwise it takes
/// how they stand now ([`derive_weld`]). Studio 0.751, a server's: 42 limits, tools/parity/probes/weld_constraint_rejoin.luau.
fn rejoin_weld(state: &mut State, reflection: &Reflection, setup: &Setup, weld: InstanceId) {
    let kept = weld_valid(state, setup, weld)
        && match parts_of(state, setup, weld) {
            [Some(part0), Some(part1)] => {
                let held = frame::affine_of(state.dom.raw_get(weld, setup.cframe0));
                let offset = inverse(&cframe_of(state, setup, part0)) * cframe_of(state, setup, part1);
                let (a, b) = (held.matrix3, offset.matrix3);
                // (twice the sine of the angle between them, by the axis it turns about)
                let turned = (a.x_axis.cross(b.x_axis) + a.y_axis.cross(b.y_axis) + a.z_axis.cross(b.z_axis)).length() * 0.5;
                (held.translation - offset.translation).abs().max_element() < 1e-5 && turned < 1e-4 && a.x_axis.dot(b.x_axis) + a.y_axis.dot(b.y_axis) + a.z_axis.dot(b.z_axis) > 0.0
            }
            _ => false,
        };
    if !kept {
        derive_weld(state, reflection, setup, weld);
    }
}

/// Part0's frame in Part1's across a joint with no Transform (a Weld's kind, a RigidConstraint): C1 * C0:Inverse(), composed so and
/// not as the inverse of C0 * C1:Inverse(), whose last float32 digit differs. Studio 0.751, a play test's server and client: each
/// AccessoryWeld's Handle beside the Head or Torso it is welded to, and a RigidConstraint's two attachments, which meet exactly
/// (tools/parity/probes/humanoid_accessory_welds.luau).
#[inline]
fn backward(c0: &Affine3A, c1: &Affine3A) -> Affine3A {
    *c1 * inverse(c0)
}

/// Whether a JointInstance of `class` turns or is posed (a Motor, a Motor6D)
fn moves(setup: &Setup, reflection: &Reflection, class: ClassId) -> bool {
    [setup.motor, setup.motor6d].into_iter().flatten().any(|motor| reflection.class(class).is_a(motor))
}

/// The CFrame of the part across `joint` from `from`, relative to `from`.
fn across(state: &State, reflection: &Reflection, setup: &Setup, joint: InstanceId, from: InstanceId) -> Affine3A {
    let class = state.dom.at(joint).class;
    let forward = match setup.kind(class) {
        Kind::WeldConstraint => frame::affine_of(state.dom.raw_get(joint, setup.cframe0)),
        Kind::Attached => return attached_across(state, setup, joint, from),
        _ => {
            let c0 = frame::affine_of(state.dom.raw_get(joint, setup.c0));
            let c1 = frame::affine_of(state.dom.raw_get(joint, setup.c1));
            let transform = match setup.motor6d {
                Some(motor) if reflection.class(class).is_a(motor) => motor_transform(state.dom.raw_get(joint, setup.transform)),
                _ => Affine3A::IDENTITY,
            };
            match legacy_angle(state, reflection, setup, joint) {
                // (from Part1's side the angle turns Part0 the same way: Part0 = Part1 * C1 * Rz(angle) * C0:Inverse(), measured)
                Some(angle) if reference(state, joint, setup.part0) != Some(from) => {
                    return inverse(&(c0 * turn_z(-angle) * transform * inverse(&c1)));
                }
                Some(angle) => c0 * turn_z(angle) * transform * inverse(&c1),
                // (a Motor6D's reverse is its forward's inverse: only the joints without a Transform were measured)
                None if transform == Affine3A::IDENTITY && reference(state, joint, setup.part0) != Some(from) && !moves(setup, reflection, class) => {
                    return backward(&c0, &c1);
                }
                None => c0 * transform * inverse(&c1),
            }
        }
    };
    if reference(state, joint, setup.part0) == Some(from) { forward } else { inverse(&forward) }
}

/// A legacy Motor's turn: its CurrentAngle about Z between C0 and C1, Part1 = Part0 * C0 * CFrame.Angles(0, 0, CurrentAngle) *
/// C1:Inverse() (Studio 0.747, a playing client and its server: a write places it at once, and each simulation step turns it toward
/// DesiredAngle, [`step_motors`]; tools/parity/probes/legacy_motors.luau). A Motor6D turns so until its Transform is first written,
/// and from then by its Transform alone. None for no turn (an angle of 0 leaves the arithmetic as it was).
#[doc(hidden)]
pub fn legacy_angle(state: &State, reflection: &Reflection, setup: &Setup, joint: InstanceId) -> Option<f32> {
    let class = reflection.class(state.dom.at(joint).class);
    if !setup.motor.is_some_and(|motor| class.is_a(motor)) {
        return None;
    }
    if setup.motor6d.is_some_and(|motor6d| class.is_a(motor6d)) && state.joints.is_transformed(joint) {
        return None;
    }
    let angle = state.dom.number(joint, setup.current_angle?)? as f32;
    (angle != 0.0).then_some(angle)
}

/// Whether a Motor whose DesiredAngle is `held` keeps it over a write of `angle`: a Motor6D (`posed`) one less than 0.001 away, a
/// legacy Motor one within 2 degrees for each 1 + |angle| (its bounds to the float32 from eleven angles between -4 and 100, up and
/// down: Studio 0.751, tools/parity/probes/motor_goal_writes.luau). An angle that is not finite is taken.
#[doc(hidden)]
pub fn holds(held: f32, angle: f32, posed: bool) -> bool {
    const NEAR: f32 = std::f32::consts::PI / 90.0;
    let apart = (angle - held).abs();
    if posed { apart < 0.001 } else { angle.is_finite() && apart <= NEAR * (angle.abs() + 1.0) }
}

/// Moves a part the assembly code computed: stored, the engine's hooks told, no Changed events. Its component stays settled.
fn place(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, part: InstanceId, cframe: &Affine3A) {
    let before = cframe_of(state, setup, part);
    let mut placing = Raised::new(state, |joints| &mut joints.placing);
    if core::raw_set_unsignalled(&mut placing, reflection, hooks, part, setup.cframe, frame::cframe_value(cframe)) {
        unread::note(&mut placing, part, before);
    }
}

/// Settles an assembly: every part where its joints put it from the anchor. `tolerant`: one already exactly there is not written
/// again. How many parts it placed, but for the one that was moved.
fn settle(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, assembly: &Assembly, anchor: Anchor, tolerant: bool) -> usize {
    settle_with_skip(state, reflection, hooks, setup, assembly, anchor, Settling { tolerant, skip_place_memo: false }).0
}

/// Whether the parts of an assembly that a write moved go along for good: it is as it was built, and the write is not a BulkMoveTo of a
/// part below its root (unread.rs).
fn carries(state: &State, assembly: &Assembly, anchor: Anchor) -> bool {
    let below = matches!(anchor, Anchor::Moved(index, _) if index != 0);
    !(below && state.joints.bulk > 0) && state.joints.unread.is_built(assembly.nodes.iter().map(|node| node.part))
}

/// [`settle`] for an assembly that a CFrame write moved: its parts go along for good, or stay unread ([`carries`]).
fn carry(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, assembly: &Assembly, anchor: Anchor, tolerant: bool) -> usize {
    if !carries(state, assembly, anchor) {
        return settle(state, reflection, hooks, setup, assembly, anchor, tolerant);
    }
    let placed = settle(&mut Raised::new(state, |joints| &mut joints.unread.carrying), reflection, hooks, setup, assembly, anchor, tolerant);
    // (those that a C0 or C1 write had moved, and those that were in place already)
    for node in &assembly.nodes {
        if state.joints.unread.is_empty() {
            break;
        }
        state.joints.unread.take(node.part);
    }
    placed
}

/// How [`settle_with_skip`] places an assembly's parts.
#[derive(Clone, Copy)]
struct Settling {
    /// A part already exactly where it belongs is not written again
    tolerant: bool,
    /// Its component's kept state is left as it is while the parts are placed: the caller counts them ([`settle_roots`])
    skip_place_memo: bool,
}

fn settle_with_skip(
    state: &mut State,
    reflection: &Reflection,
    hooks: &Hooks,
    setup: &Setup,
    assembly: &Assembly,
    anchor: Anchor,
    Settling { tolerant, skip_place_memo }: Settling,
) -> (usize, usize) {
    // The root is never placed through the joints: a Motor6D.Transform set since the parts were
    // last placed would swing it (an anchored root too) about the moved part. It is stored as a
    // client stores a part's CFrame: `before`'s transposed inverse squares any stretch the root
    // carries, so unstored it doubled its error with each part a BulkMoveTo wrote
    let (fixed, root) = match anchor {
        Anchor::Root => (0, cframe_of(state, setup, assembly.nodes[0].part)),
        Anchor::Moved(index, before) => {
            let moved = cframe_of(state, setup, assembly.nodes[index].part) * inverse(&before);
            (index, frame::stored_transform(&(moved * cframe_of(state, setup, assembly.nodes[0].part))))
        }
    };
    let places = placed_from(state, setup, assembly, root);
    let mut placed = 0;
    let mut changed = 0;
    // (a part that is written while a joint holds it stands, once the joint goes, where the joint held it: unread.rs)
    let held = match anchor {
        Anchor::Moved(index, before) if index != 0 => {
            unread::note(state, assembly.nodes[index].part, before);
            true
        }
        _ => false,
    };
    // (its root is where the write puts it, but for BulkMoveTo's, which leaves the root unread too)
    let first_unread = usize::from(!(held && state.joints.bulk > 0));
    let mut placing = PlacingGuard::new(state);
    for (index, node) in assembly.nodes.iter().enumerate() {
        step();
        let target = places[index];
        let current = cframe_of(&placing, setup, node.part);
        // (one a float step away moves too: studio_assembly_centres.luau, weld_places_kept.luau, Studio 0.751)
        if (tolerant || index == fixed) && current == target {
            continue;
        }
        if skip_place_memo {
            placing.joints.placing_skip_part = Some(node.part);
        }
        if core::raw_set_unsignalled(&mut placing, reflection, hooks, node.part, setup.cframe, frame::cframe_value(&target)) {
            changed += 1;
            if index != fixed && index >= first_unread {
                unread::note(&mut placing, node.part, current);
            }
        }
        if skip_place_memo {
            placing.joints.placing_skip_part = None;
        }
        placed += usize::from(index != fixed);
    }
    (placed, changed)
}

/// Keep the first 32 transforms inline so typical rigs settle without allocating.
struct SmallPlaces {
    inline: [Affine3A; 32],
    spill: Vec<Affine3A>,
}

impl std::ops::Index<usize> for SmallPlaces {
    type Output = Affine3A;

    #[inline]
    fn index(&self, index: usize) -> &Affine3A {
        if index < self.inline.len() { &self.inline[index] } else { &self.spill[index - self.inline.len()] }
    }
}

/// Where the joints put each node of an assembly whose root is at `root`: each part from its parent's place in the world, parent *
/// (C0 * C1:Inverse()), and not the root times the joints multiplied up from it, whose last float32 digits differ (Studio 0.751, a
/// play test's server and client: all 15 parts of an R15 rig, tools/parity/probes/description_rig_frames.luau "free placed").
fn placed_from(state: &State, setup: &Setup, assembly: &Assembly, root: Affine3A) -> SmallPlaces {
    let inline = [Affine3A::IDENTITY; 32];
    let spill = Vec::with_capacity(assembly.nodes.len().saturating_sub(inline.len()));
    let mut places = SmallPlaces { inline, spill };
    for (index, node) in assembly.nodes.iter().enumerate() {
        let place = match node.parent.as_ref() {
            None => root,
            Some(edge) => places[edge.parent] * across_edge(state, setup, edge),
        };
        if index < places.inline.len() {
            places.inline[index] = place;
        } else {
            places.spill.push(place);
        }
    }
    places
}

/// Settles the assemblies of `seeds` from their roots, from their kept components (walked when not kept); a part already exactly
/// where its joints put it is not written again.
#[doc(hidden)]
pub fn settle_from_roots(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, seeds: &[InstanceId]) {
    settle_roots(state, reflection, hooks, setup, seeds, true);
}

/// [`settle_from_roots`]; `tolerant` false: every part placed where its joints put it, as the simulation step places the parts of
/// the assemblies whose joints it turned ([`step_transforms`], [`step_motors`]).
fn settle_roots(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, seeds: &[InstanceId], tolerant: bool) {
    state.joints.visited_epoch = state.joints.visited_epoch.wrapping_add(1);
    if state.joints.visited_epoch == 0 {
        state.joints.visited_epoch = 1;
        state.joints.visited_mark.fill((0, 0));
    }
    let epoch = state.joints.visited_epoch;
    for &seed in seeds {
        if state.joints.visited_mark.get(seed.index as usize).copied() == Some((epoch, seed.generation))
            || !is_part(state, reflection, setup, seed)
        {
            continue;
        }
        let Some(found) = component(state, reflection, setup, seed) else {
            let slot = seed.index as usize;
            if state.joints.visited_mark.len() <= slot {
                state.joints.visited_mark.resize(slot + 1, (0, 0));
            }
            state.joints.visited_mark[slot] = (epoch, seed.generation);
            continue;
        };
        let tree = assemblies_of(state, reflection, setup, &found, seed, None, true);
        let skip_memo = found.memo.borrow().centre.is_empty();
        let mut total_changed = 0usize;
        for assembly in &tree.list {
            for node in &assembly.nodes {
                let slot = node.part.index as usize;
                if state.joints.visited_mark.len() <= slot {
                    state.joints.visited_mark.resize(slot + 1, (0, 0));
                }
                state.joints.visited_mark[slot] = (epoch, node.part.generation);
            }
            if assembly.nodes.len() > 1 {
                total_changed += settle_with_skip(state, reflection, hooks, setup, assembly, Anchor::Root, Settling { tolerant, skip_place_memo: skip_memo }).1;
            }
        }
        if skip_memo && total_changed > 0 {
            let mut memo = found.memo.borrow_mut();
            memo.placed = memo.placed.wrapping_add(total_changed as u64);
        }
        // (settled from the roots, every part is where its joints put it)
        found.settled.set(true);
    }
    // (the simulation step places every part)
    if !tolerant {
        state.joints.unread.clear();
    }
}

#[doc(hidden)]
pub fn changed(state: &mut State, reflection: &Reflection, hooks: &Hooks, id: InstanceId, name: NameId, old: Option<&Value>) {
    let Some(setup) = setup_of(state) else {
        // (no joint made yet: a part's Anchored write is still a link change of its assembly of one)
        if let Some(setup) = &state.joints.setup
            && name == setup.anchored
            && state.joints.quiet == 0
            && state.joints.batch == 0
            && reflection.class(state.dom.at(id).class).is_a(setup.base_part)
        {
            let setup = setup.clone();
            lone_reanchored(state, reflection, &setup, id);
        }
        return;
    };
    if let Some(modes) = &setup.list_modes && (name == setup.enabled || name == setup.part0 || name == setup.part1
        || Some(name) == setup.attachment0 || Some(name) == setup.attachment1 || Some(name) == modes.mode || Some(name) == modes.relative_to)
        && matches!(setup.kind(state.dom.at(id).class), Kind::Solver(_) | Kind::Rotate) {
        ensure_scanned(state, reflection, &setup);
        index_joint(state, reflection, &setup, id);
        refresh_attached(state, reflection, &setup, id, None);
        return;
    }
    if name == setup.cframe {
        if state.joints.quiet > 0 {
            return;
        }
        if !reflection.class(state.dom.at(id).class).is_a(setup.base_part) {
            // (an attachment an attached joint names, or a Bone or Attachment one hangs from: its parts are placed with the
            // simulation step)
            if !state.joints.by_attachment.is_empty() && state.joints.by_attachment.contains_key(&id) {
                attachment_changed(state, reflection, hooks, &setup, id, true);
            }
            if !state.joints.by_carrier.is_empty() && state.joints.by_carrier.contains_key(&id) {
                carrier_changed(state, reflection, hooks, &setup, id, true);
            }
            return;
        }
        let before = match old {
            Some(value) => frame::affine_of(Some(value)),
            None => cframe_of(state, &setup, id),
        };
        if state.joints.batch > 0 {
            note_batch_write(state, id, before);
            return;
        }
        part_moved(state, reflection, hooks, &setup, id, before);
    } else if Some(name) == setup.is_kinematic {
        if setup.kind(state.dom.at(id).class) == Kind::Attached {
            kinematic_changed(state, reflection, hooks, &setup, id);
        }
    } else if name == setup.c0 || name == setup.c1 || name == setup.part0 || name == setup.part1 || name == setup.enabled || Some(name) == setup.current_angle || Some(name) == setup.attachment0 || Some(name) == setup.attachment1 {
        let kind = setup.kind(state.dom.at(id).class);
        if kind == Kind::Other {
            return;
        }
        // (an attached joint's attachments are its Part0 and Part1; a JointInstance has none, any other constraint is nothing here)
        let attachment = Some(name) == setup.attachment0 || Some(name) == setup.attachment1;
        if attachment != (kind == Kind::Attached) && !(kind == Kind::Attached && name == setup.enabled) {
            return;
        }
        let name = if attachment { setup.part0 } else { name };
        if Some(name) == setup.current_angle {
            note_turning(state, reflection, &setup, id);
        }
        // (a C0, C1 or CurrentAngle write places parts and links nothing new)
        let placing = name == setup.c0 || name == setup.c1 || Some(name) == setup.current_angle;
        ensure_scanned(state, reflection, &setup);
        // (the assemblies of the parts it linked and links read their motion again once the write is done: a C0 or C1 moves the parts
        // it places within their assembly too)
        if state.joints.regroups() {
            let old = state.joints.indexed.get(&id).map(|entry| entry.parts).unwrap_or_default();
            for part in old.into_iter().chain(parts_of(state, &setup, id)).flatten() {
                state.joints.regroup(part);
            }
        }
        // (a joint re-pointed to other parts: the link it made ends and the one it makes starts, as two link changes would)
        if (name == setup.part0 || name == setup.part1)
            && state.joints.quiet == 0
            && state.joints.batch == 0
            && !state.joints.indexed.get(&id).is_some_and(|old| old.parts == parts_of(state, &setup, id))
        {
            repointed(state, reflection, hooks, &setup, id, kind);
            refresh_attached(state, reflection, &setup, id, None);
            return;
        }
        index_joint(state, reflection, &setup, id);
        let links = name == setup.part0 || name == setup.part1 || name == setup.enabled && state.dom.boolean(id, setup.enabled) != Some(false);
        let flips = if !placing { relink(state, reflection, &setup, id) } else { [None, None] };
        if !placing {
            refresh_attached(state, reflection, &setup, id, None);
        }
        if kind == Kind::WeldConstraint && links {
            rejoin_weld(state, reflection, &setup, id);
        }
        // (enabling or disabling a joint that links two parts: their kept components join or split)
        if let (true, Some((first, second, on))) = (name == setup.enabled && state.joints.quiet == 0 && state.joints.batch == 0, clean_flip(&flips)) {
            link_changed(state, reflection, hooks, &setup, id, [first, second], on);
            return;
        }
        drop_flipped(&mut state.joints, &flips);
        if state.joints.quiet > 0 {
            return;
        }
        if state.joints.batch > 0 {
            state.joints.batch_seeds.extend(parts_of(state, &setup, id).into_iter().flatten());
            return;
        }
        // (a write that neither made nor broke a link on a joint that links nothing cannot move any part)
        if flips.iter().all(Option::is_none) && linked_pair(&state.joints, id).is_none() {
            return;
        }
        let seeds: Vec<InstanceId> = parts_of(state, &setup, id).into_iter().flatten().collect();
        // (an Enabled write that links nothing new places nothing in settled components, whose parts are where their joints put them)
        if name == setup.enabled && !seeds.is_empty() && seeds.iter().all(|seed| state.joints.components.get(seed).is_some_and(|found| found.settled.get() && found.derived.get())) {
            return;
        }
        settle_from_roots(state, reflection, hooks, &setup, &seeds);
    } else if name == setup.anchored {
        // (the assemblies as they were, which the write set aside, and whether the component was settled: stored)
        let (before, settled) = match state.joints.before_anchor.take().filter(|&(part, ..)| part == id) {
            Some((_, tree, settled)) => (tree, settled),
            None => (None, false),
        };
        // Anchoring splits or joins assemblies: a joint that links up again moves what hangs below it
        if state.joints.quiet > 0 || !reflection.class(state.dom.at(id).class).is_a(setup.base_part) {
            return;
        }
        if !state.joints.by_part.contains_key(&id) {
            if state.joints.batch == 0 {
                lone_reanchored(state, reflection, &setup, id);
            }
            return;
        }
        if state.joints.batch > 0 {
            state.joints.batch_seeds.push(id);
            return;
        }
        ensure_scanned(state, reflection, &setup);
        reanchored(state, reflection, hooks, &setup, id, before, settled);
        // (each of its component's assemblies may change: the part's, and of several anchored parts each one's, whose parts claims
        // gives again)
        if state.joints.regroups() {
            state.joints.regroup(id);
            if let Some(found) = component(state, reflection, &setup, id) {
                state.joints.regrouped.extend(found.anchored.borrow().iter().copied());
            }
        }
    } else if Some(name) == setup.desired_angle || Some(name) == setup.max_velocity {
        // (a legacy motor given somewhere to turn to, or a speed: step_motors)
        note_turning(state, reflection, &setup, id);
    } else if name == setup.transform {
        // (a Motor6D's or an AnimationConstraint's: its parts are no longer where it puts them until the simulation step)
        let class = state.dom.at(id).class;
        if transformed_class(reflection, &setup, class) {
            if setup.kind(class) != Kind::Attached {
                state.joints.mark_transformed(id);
            }
            transform_written(state, &setup, id);
        } else if setup.hang(class) == Hang::Bone {
            // (a Bone an attached joint names, or one its attachments hang from: the joint places its parts where the animation puts
            // the Bone, with the simulation step)
            if !state.joints.by_attachment.is_empty() && let Some(joints) = state.joints.by_attachment.get(&id).cloned() {
                for joint in joints {
                    if alive(state, joint) && setup.kind(state.dom.at(joint).class) == Kind::Attached {
                        transform_written(state, &setup, joint);
                    }
                }
            }
            if !state.joints.by_carrier.is_empty() && state.joints.by_carrier.contains_key(&id) {
                carrier_changed(state, reflection, hooks, &setup, id, true);
            }
        }
    } else if let Some((_, root)) = state.joints.before_rank.take().filter(|&(part, _)| part == id) {
        ranked_again(state, reflection, hooks, &setup, id, root);
    }
}

/// `part`'s Size, Massless, RootPriority or Name was written, in an assembly whose root was `root`: with another root its parts are
/// placed again from that one, each a float step off at most, and with the same one none is (Studio 0.751, a server's, 88 writes and
/// the RootPriority steps of tools/parity/probes/weld_places_reroot.luau).
fn ranked_again(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, part: InstanceId, root: InstanceId) {
    if state.joints.quiet > 0 || (part != root && !root_first(state, reflection, part, root)) {
        return;
    }
    if state.joints.batch > 0 {
        state.joints.batch_seeds.push(part);
        return;
    }
    if root_part(state, reflection, part).is_some_and(|now| now != root) {
        settle_from_roots(state, reflection, hooks, setup, &[part]);
    }
}

/// An attached joint's IsKinematic changed: it links or unlinks its parts at once (their components are walked again); one that links
/// places them at once at rest, as if its Transform were the identity, and with its Transform from the next simulation step (Studio
/// 0.747, a playing client and its server, two sessions: AssemblyRootPart reads the joined root at once, the part is at Part0 *
/// Attachment0.CFrame * Attachment1.CFrame:Inverse() and from PostSimulation on where the Transform puts it, the Transform kept;
/// animation_constraints.luau. An Enabled write that links places it with its Transform at once.)
fn kinematic_changed(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, joint: InstanceId) {
    ensure_scanned(state, reflection, setup);
    if state.joints.regroups() {
        for part in parts_of(state, setup, joint).into_iter().flatten() {
            state.joints.regroup(part);
        }
    }
    // (its parts' lists of joints take it out, the last one taking its place, and put it back at the end, as a client's do: Studio
    // 0.747, a playing client and its server, rigid_constraints.luau)
    state.joints.detach_listed(joint);
    refresh_attached(state, reflection, setup, joint, None);
    index_joint(state, reflection, setup, joint);
    let flips = relink(state, reflection, setup, joint);
    drop_flipped(&mut state.joints, &flips);
    if linked_pair(&state.joints, joint).is_some() {
        if state.joints.quiet == 0 && state.joints.batch == 0 {
            let seeds: Vec<InstanceId> = parts_of(state, setup, joint).into_iter().flatten().collect();
            state.joints.resting = Some(joint);
            settle_from_roots(state, reflection, hooks, setup, &seeds);
            state.joints.resting = None;
        }
        transform_written(state, setup, joint);
    }
}

/// An Enabled write linked (`on`) or unlinked the two parts `parts` (Part0's first) of `joint`: their kept components join or split
/// ([`Joints::join`], [`Joints::unlink`]) instead of being walked again, and what the write moves is placed: the side a split leaves
/// without its root, or the side a join hangs from the other's root, each part where the joints put it, as settling the whole
/// assemblies from their roots would (the parts whose paths from their root did not change, in a settled component, have nothing to
/// place). Components that are not kept, or whose roots the change moves, are walked and settled again as before. The work clock
/// charges the link change ([`charge_link`]).
fn link_changed(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, joint: InstanceId, parts: [InstanceId; 2], on: bool) {
    let seeds: Vec<InstanceId> = parts_of(state, setup, joint).into_iter().flatten().collect();
    let places = state.joints.indexed[&joint].places;
    state.joints.unsettled = None;
    let shape = if on {
        let (skip, mut walked) = (FxHashSet::from_iter([joint]), Walked::default());
        let sides = parts.map(|part| side_of(state, reflection, setup, part, &skip, &mut walked));
        let (shape, best) = link_shape(state, reflection, setup, parts, &sides, None);
        link_started(state, reflection, hooks, setup, joint, parts, &seeds, true);
        if let (Some(best), Some(found)) = (best, state.joints.components.get(&parts[0])) {
            found.ranked.set(Some(best));
        }
        shape
    } else {
        // (the best of the component before it splits, when known: the side that keeps it keeps its root)
        let ranked = state.joints.components.get(&parts[0]).and_then(|found| found.ranked.get());
        if state.joints.unlink(joint, parts, places).is_none() {
            drop_flipped(&mut state.joints, &[Some((parts[0], false)), Some((parts[1], false))]);
        }
        let (skip, mut walked) = (FxHashSet::from_iter([joint]), Walked::default());
        let sides = parts.map(|part| side_of(state, reflection, setup, part, &skip, &mut walked));
        let (shape, _) = link_shape(state, reflection, setup, parts, &sides, ranked);
        settle_unsettled(state, reflection, hooks, setup, &seeds);
        shape
    };
    let rigid = parts.iter().all(|&part| anchored(state, setup, part));
    let joint = ordered(&state.joints, joint);
    charge_link(state, reflection, setup, &parts, Change { ends: !on, starts: on, links: 1, rigid, joint, shape, ..Change::default() });
}

/// What a link change did to its parts' assemblies, for its price ([`charge_link`]): whether it closed or opened cycles in a
/// component holding no anchored part (its parts in one such component before and after: no assembly changes), and how many parts
/// it re-rooted beyond the first of each side it re-rooted (the side a split left without its root, or the side a join hangs from
/// the other's root), with whether those left or joined an assembly holding an anchored part. Worked out from the kept components
/// alone (nothing when they are not kept): a few lookups.
#[derive(Clone, Copy, Default)]
struct Shape {
    free_cycle: bool,
    rerooted: usize,
    anchored: bool,
    cycles: usize,
}

/// A side of a link change, for its price ([`Shape`]): its kept component, else its parts as a walk finds them that passes by the
/// change's own joints, else the part alone. The same answers either way, so the price does not hang on what is kept.
enum Side {
    Kept(Rc<Component>),
    Walked(Rc<WalkedSide>),
    Lone(InstanceId),
}

/// The parts a walk for [`side_of`] found, and whether one of them is anchored.
struct WalkedSide {
    parts: FxHashSet<InstanceId>,
    anchored: bool,
}

/// The sides one price's walks found, by part, so each component is walked once (None: the part alone).
#[derive(Default)]
struct Walked(FxHashMap<InstanceId, Option<Rc<WalkedSide>>>);

impl Side {
    /// Its parts beyond its first
    fn beyond(&self) -> usize {
        match self {
            Side::Kept(found) => found.links.borrow().len().saturating_sub(1),
            Side::Walked(walked) => walked.parts.len() - 1,
            Side::Lone(_) => 0,
        }
    }

    fn anchored(&self, state: &State, setup: &Setup) -> bool {
        match self {
            Side::Kept(found) => !found.anchored.borrow().is_empty(),
            Side::Walked(walked) => walked.anchored,
            Side::Lone(part) => anchored(state, setup, *part),
        }
    }

    fn contains(&self, part: InstanceId) -> bool {
        match self {
            Side::Kept(found) => found.links.borrow().contains_key(&part),
            Side::Walked(walked) => walked.parts.contains(&part),
            Side::Lone(lone) => *lone == part,
        }
    }

    /// Which component it is, for telling sides apart (None for a part alone)
    fn key(&self) -> Option<usize> {
        match self {
            Side::Kept(found) => Some(Rc::as_ptr(found) as usize),
            Side::Walked(walked) => Some(Rc::as_ptr(walked) as usize),
            Side::Lone(_) => None,
        }
    }

    /// Its best ranked part ([`ranks_better`] over its parts, whether or not one is anchored: kept in a kept component's `ranked`
    /// once worked out); None when a rank is not a number.
    fn best(&self, state: &State, reflection: &Reflection, setup: &Setup) -> Option<InstanceId> {
        let best_of = |parts: &mut dyn Iterator<Item = InstanceId>| {
            let mut best = parts.next()?;
            (!root_rank(state, reflection, setup, best).2.is_nan()).then_some(())?;
            for part in parts {
                if ranks_better(state, reflection, setup, best, part)? {
                    best = part;
                }
            }
            Some(best)
        };
        match self {
            Side::Kept(found) => {
                if let Some(best) = found.ranked.get() {
                    return Some(best);
                }
                let mut parts = found.links.borrow().keys().copied().collect::<Vec<_>>().into_iter();
                let best = best_of(&mut parts)?;
                found.ranked.set(Some(best));
                Some(best)
            }
            Side::Walked(walked) => best_of(&mut walked.parts.iter().copied()),
            Side::Lone(part) => best_of(&mut std::iter::once(*part)),
        }
    }
}

/// The side of a link change `part` is on ([`Side`]): its kept component, else a walk from it passing by `skip` (the change's own
/// joints, whose links are counted already when it starts them), kept in `walked` for the price's other links.
fn side_of(state: &State, reflection: &Reflection, setup: &Setup, part: InstanceId, skip: &FxHashSet<InstanceId>, walked: &mut Walked) -> Side {
    if let Some(found) = state.joints.components.get(&part) {
        return Side::Kept(found.clone());
    }
    if let Some(side) = walked.0.get(&part) {
        return match side {
            Some(side) => Side::Walked(side.clone()),
            None => Side::Lone(part),
        };
    }
    let mut parts = vec![part];
    let mut seen: FxHashSet<InstanceId> = FxHashSet::default();
    seen.insert(part);
    let mut index = 0;
    while index < parts.len() {
        step();
        for (joint, other) in edges(state, reflection, setup, parts[index]) {
            if !skip.contains(&joint) && seen.insert(other) {
                parts.push(other);
            }
        }
        index += 1;
    }
    if parts.len() == 1 {
        walked.0.insert(part, None);
        return Side::Lone(part);
    }
    let side = Rc::new(WalkedSide { anchored: parts.iter().any(|&part| anchored(state, setup, part)), parts: seen });
    for &part in &parts {
        walked.0.insert(part, Some(side.clone()));
    }
    Side::Walked(side)
}

/// The [`Shape`] of a single link between `parts` starting or ending, its `sides` before it starts or after it ends: a cycle when one
/// side holds both parts; else the side that holds no anchored part when the other does, or of two holding none the side without the
/// better best (`ranked`: the best of the component a split came from, when known; the side holding it keeps its root) re-roots;
/// none when both hold anchored parts (each part keeps the anchored part a client gives it, joints.rs claims). With the joined
/// component's best, when worked out.
fn link_shape(state: &State, reflection: &Reflection, setup: &Setup, parts: [InstanceId; 2], sides: &[Side; 2], ranked: Option<InstanceId>) -> (Shape, Option<InstanceId>) {
    if sides[0].contains(parts[1]) {
        return (Shape { free_cycle: !sides[0].anchored(state, setup), ..Shape::default() }, None);
    }
    match [0, 1].map(|side| sides[side].anchored(state, setup)) {
        [true, true] => (Shape::default(), None),
        [true, false] => (Shape { rerooted: sides[1].beyond(), anchored: true, ..Shape::default() }, None),
        [false, true] => (Shape { rerooted: sides[0].beyond(), anchored: true, ..Shape::default() }, None),
        [false, false] => {
            if let Some(ranked) = ranked {
                let holder = usize::from(!sides[0].contains(ranked));
                if sides[holder].contains(ranked) {
                    if let Side::Kept(found) = &sides[holder] {
                        found.ranked.set(Some(ranked));
                    }
                    return (Shape { rerooted: sides[1 - holder].beyond(), ..Shape::default() }, None);
                }
            }
            let (Some(first), Some(second)) = (sides[0].best(state, reflection, setup), sides[1].best(state, reflection, setup)) else { return (Shape::default(), None) };
            match ranks_better(state, reflection, setup, first, second) {
                Some(true) => (Shape { rerooted: sides[0].beyond(), ..Shape::default() }, Some(second)),
                Some(false) => (Shape { rerooted: sides[1].beyond(), ..Shape::default() }, Some(first)),
                None => (Shape::default(), None),
            }
        }
    }
}

/// The [`Shape`] of the links a Parent write starts (`started`, each joint with its parts), before they join: cycles among parts
/// none of which is anchored when every one links two parts of one such component; else the parts beyond the first of each side
/// holding no anchored part that a link joins to one holding an anchored part (pieces put back on an anchored part), and the links
/// that each close a cycle in an assembly holding an anchored part (but parallel ones: another joint links the same two parts).
fn started_shape(state: &State, reflection: &Reflection, setup: &Setup, started: &[(InstanceId, [InstanceId; 2])]) -> Shape {
    if started.is_empty() {
        return Shape::default();
    }
    let skip: FxHashSet<InstanceId> = started.iter().map(|&(joint, _)| joint).collect();
    let mut walked = Walked::default();
    let sides: Vec<[Side; 2]> = started.iter().map(|&(_, parts)| parts.map(|part| side_of(state, reflection, setup, part, &skip, &mut walked))).collect();
    let free_cycle = sides.iter().zip(started).all(|(sides, (_, parts))| sides[0].contains(parts[1]) && !sides[0].anchored(state, setup));
    if free_cycle {
        return Shape { free_cycle, ..Shape::default() };
    }
    let mut counted: FxHashSet<usize> = FxHashSet::default();
    let (mut rerooted, mut cycles) = (0usize, 0usize);
    for (sides, (_, parts)) in sides.iter().zip(started) {
        if sides[0].contains(parts[1]) {
            let parallel = matches!(state.joints.pairs.get(&pair_key(*parts)), Some(PairLinks::Many(_)));
            cycles += usize::from(!parallel && sides[0].anchored(state, setup));
            continue;
        }
        let held = [0, 1].map(|index| sides[index].anchored(state, setup));
        for index in 0..2 {
            let side = &sides[index];
            if !held[index] && held[1 - index] && side.key().is_some_and(|key| counted.insert(key)) {
                rerooted += side.beyond();
            }
        }
    }
    Shape { rerooted, anchored: rerooted > 0, cycles, ..Shape::default() }
}

/// Whether `second` ranks better than `first` as the root of parts none of which is anchored ([`root_rank`], then the later made);
/// None when either's rank is not a number.
fn ranks_better(state: &State, reflection: &Reflection, setup: &Setup, first: InstanceId, second: InstanceId) -> Option<bool> {
    let (rank_first, rank_second) = (root_rank(state, reflection, setup, first), root_rank(state, reflection, setup, second));
    if rank_first.2.is_nan() || rank_second.2.is_nan() {
        return None;
    }
    let serial = |part: InstanceId| state.dom.at(part).serial;
    Some(
        rank_second.0 != rank_first.0 && rank_second.0
            || rank_second.0 == rank_first.0
                && (rank_second.1 > rank_first.1 || rank_second.1 == rank_first.1 && (rank_second.2 > rank_first.2 || rank_second.2 == rank_first.2 && serial(second) > serial(first))),
    )
}

/// The link of `joint` between `parts` (Part0's first) started: their kept components join ([`Joints::join`]) and the side that
/// hangs from the other's root is placed ([`attach`]), or, when the components are not kept or the join moves their roots, the
/// assemblies of `seeds` settle from their roots.
fn link_started(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, joint: InstanceId, parts: [InstanceId; 2], seeds: &[InstanceId], hold: bool) {
    let places = state.joints.indexed[&joint].places;
    let plan = attach_plan(state, reflection, setup, joint, parts);
    let anchored_parts = parts.map(|part| anchored(state, setup, part));
    // (the parts' assemblies the side that keeps its roots kept, for the joined component: taken before the join forgets them)
    let roots = plan.as_ref().and_then(|plan| plan.kept.as_ref()).and_then(|kept| kept.take_roots());
    match state.joints.join(joint, parts, places, anchored_parts, None, None) {
        Some(found) => match plan {
            Some(plan) => attach(state, reflection, hooks, setup, &found, plan, roots),
            None => settle_from_roots(state, reflection, hooks, setup, seeds),
        },
        None => {
            drop_flipped(&mut state.joints, &[Some((parts[0], true)), Some((parts[1], true))]);
            settle_from_roots(state, reflection, hooks, setup, seeds);
        }
    }
    // (a client works out the motion of the end the joined side hangs from, and keeps it in each part from the root to that end; a
    // write that starts several links, as a model of welded parts entering, leaves none)
    if hold && state.joints.motion {
        let [first, second] = parts.map(|part| root_path(state, reflection, part));
        if first.first().is_some() && first.first() == second.first() {
            super::gravity::hold_path(state, if first.len() <= second.len() { &first } else { &second });
        }
    }
}

/// The parts from the root of `part`'s assembly down its tree to `part` (the root first, `part` last; `part` alone when it links no
/// other part): the path a client works a part's motion out along (world/gravity.rs hold_path).
#[doc(hidden)]
pub fn root_path(state: &mut State, reflection: &Reflection, part: InstanceId) -> Vec<InstanceId> {
    let Some(setup) = setup_of(state) else { return vec![part] };
    let Some(found) = component(state, reflection, &setup, part) else { return vec![part] };
    let path = match found.kept_path(part) {
        Some(path) => path,
        None => tree_path(&assemblies_of(state, reflection, &setup, &found, part, None, true), part).unwrap_or_default(),
    };
    let mut parts: Vec<InstanceId> = path.iter().map(|&(_, parent)| parent).collect();
    parts.push(part);
    parts
}

/// The links of `started` (each joint with its parts, from one Parent write into a world) but the one at `skip` (left for
/// [`link_started`]) join their parts' components in turn ([`Joints::join`]), a part in none whose links all started a component of
/// one at its first, so the components are kept, not walked again: what it costs follows the parts that joined (the smaller side of
/// each join), not the components they joined. When a part's component is not kept (or none are), every component the links touch
/// goes, for the next walk.
fn join_started(state: &mut State, setup: &Setup, started: &[(InstanceId, [InstanceId; 2])], skip: usize) {
    let mut count: FxHashMap<InstanceId, usize> = FxHashMap::default();
    for (_, parts) in started {
        for &part in parts {
            *count.entry(part).or_default() += 1;
        }
    }
    let joints = &state.joints;
    let fresh: FxHashSet<InstanceId> = count
        .iter()
        .filter(|&(part, &links)| !joints.components.contains_key(part) && joints.by_part.get(part).map_or(0, |list| list.linking) == links)
        .map(|(&part, _)| part)
        .collect();
    let mut later = Later::default();
    for (index, &(joint, parts)) in started.iter().enumerate() {
        if index == skip {
            continue;
        }
        let places = state.joints.indexed[&joint].places;
        let anchored_parts = parts.map(|part| anchored(state, setup, part));
        if state.joints.join(joint, parts, places, anchored_parts, Some(&fresh), Some(&mut later)).is_none() {
            for &(_, parts) in started {
                for part in parts {
                    state.joints.drop_component(part);
                }
            }
            return;
        }
    }
    state.joints.insert_later(later);
}

/// The assemblies of `seeds` settle from their roots, but in a settled component (a side that kept its root and its paths), which
/// places nothing.
fn settle_unsettled(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, seeds: &[InstanceId]) {
    let unsettled: Vec<InstanceId> = seeds.iter().copied().filter(|seed| !state.joints.components.get(seed).is_some_and(|found| found.settled.get())).collect();
    settle_from_roots(state, reflection, hooks, setup, &unsettled);
}

/// A Part0 or Part1 write named other parts for `joint` (of `kind`; not the assembly code's own, nor inside a batch): the link it
/// made between its old parts ends, which leaves their kept component, split when nothing else links its sides ([`Joints::unlink`]),
/// and the link it makes between its new parts starts ([`link_started`]), instead of the components being walked again; the new
/// parts' assemblies are settled where they are not known to be. A client spends on it what it spends on a joint disabled or
/// enabled ([`charge_link`], the old parts' and the new parts' components counted): Studio 0.747, a leaf's weld re-pointed in a
/// star of 10,000 parts 874 us at a frame's start, its Part1 set to nil 885, its Part0 re-pointed 926, a later one 10 to 17 us.
fn repointed(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, joint: InstanceId, kind: Kind) {
    let ended = linked_pair(&state.joints, joint);
    // (the order it named its old pair in, which the parallel joints left there are weighed against: charge_link)
    let before = ordered(&state.joints, joint);
    let flips = reindex(state, reflection, setup, joint, true);
    if kind == Kind::WeldConstraint {
        rejoin_weld(state, reflection, setup, joint);
    }
    state.joints.unsettled = None;
    let started = match clean_flip(&flips) {
        Some((first, second, true)) => Some([first, second]),
        _ => None,
    };
    match started {
        Some(parts) => {
            let seeds: Vec<InstanceId> = parts_of(state, setup, joint).into_iter().flatten().collect();
            link_started(state, reflection, hooks, setup, joint, parts, &seeds, true);
        }
        None => {
            drop_flipped(&mut state.joints, &flips);
            if ended.is_some() || flips.iter().any(Option::is_some) {
                let seeds: Vec<InstanceId> = parts_of(state, setup, joint).into_iter().flatten().collect();
                settle_unsettled(state, reflection, hooks, setup, &seeds);
            }
        }
    }
    if ended.is_some() || started.is_some() {
        let (ends, starts) = (ended.is_some(), started.is_some());
        let parts: Vec<InstanceId> = ended.into_iter().flatten().chain(started.into_iter().flatten()).collect();
        let rigid = parts.iter().all(|&part| anchored(state, setup, part));
        let joint = if starts { ordered(&state.joints, joint) } else { before };
        charge_link(state, reflection, setup, &parts, Change { ends, starts, links: 1, rigid, joint, ..Change::default() });
    }
}

/// How a join places the side that hangs from the other's root ([`attach`]).
struct Attach {
    /// The end of the joint on the side that keeps its root, and where the joints put it from that root
    from: InstanceId,
    from_place: Affine3A,
    /// The end on the side that hangs from it
    to: InstanceId,
    joint: InstanceId,
    root: InstanceId,
    /// The kept component on the side that keeps its root, whose parts' assemblies the joined component keeps ([`KeptRoots`])
    kept: Option<Rc<Component>>,
}

/// Before `joint` joins the components of `parts`: how the join places what it moves, when one side keeps its roots (it holds an
/// anchored part and the other none, or, none anchored on either, its best ranks better than the other's), it was settled, and the
/// other side hangs from the root of the assembly its end is in (that side's one anchored part or its best; of several anchored,
/// the root its kept tree or kept roots give): then no part of that side moves and the other hangs from its end. None otherwise
/// (the joined component is settled from its roots).
fn attach_plan(state: &mut State, reflection: &Reflection, setup: &Setup, joint: InstanceId, parts: [InstanceId; 2]) -> Option<Attach> {
    let kept = parts.map(|part| state.joints.components.get(&part).cloned());
    if let [Some(first), Some(second)] = &kept
        && Rc::ptr_eq(first, second)
    {
        return None;
    }
    let anchored_count = |side: usize| match &kept[side] {
        Some(found) => found.anchored.borrow().len(),
        None => usize::from(anchored(state, setup, parts[side])),
    };
    let root_side = match (anchored_count(0), anchored_count(1)) {
        (0, 0) => {
            let best = |side: usize| match &kept[side] {
                Some(found) => found.best.get(),
                None => Some(parts[side]),
            };
            let (first, second) = (best(0)?, best(1)?);
            let (rank_first, rank_second) = (root_rank(state, reflection, setup, first), root_rank(state, reflection, setup, second));
            if rank_first.2.is_nan() || rank_second.2.is_nan() {
                return None;
            }
            let serial = |part: InstanceId| state.dom.at(part).serial;
            let better = rank_second.0 != rank_first.0 && rank_second.0
                || rank_second.0 == rank_first.0
                    && (rank_second.1 > rank_first.1 || rank_second.1 == rank_first.1 && (rank_second.2 > rank_first.2 || rank_second.2 == rank_first.2 && serial(second) > serial(first)));
            usize::from(better)
        }
        (_, 0) => 0,
        (0, _) => 1,
        _ => return None,
    };
    let from = parts[root_side];
    let root = match &kept[root_side] {
        Some(found) => {
            if !found.settled.get() || !found.derived.get() {
                return None;
            }
            match found.single_root() {
                Some(root) => root,
                None => found.kept_root(from)?,
            }
        }
        None => parts[root_side],
    };
    // (where the joined side's end is: through its tree, from the root down, as the settle computes it)
    let root_place = cframe_of(state, setup, root);
    let from_place = if from == root {
        root_place
    } else {
        let found = kept[root_side].clone()?;
        let path = match found.kept_path(from) {
            Some(path) => path,
            None => tree_path(&assemblies_of(state, reflection, setup, &found, from, None, true), from)?,
        };
        path.iter().fold(root_place, |place, &(link, parent)| place * across(state, reflection, setup, link, parent))
    };
    Some(Attach { from, from_place, to: parts[1 - root_side], joint, root, kept: kept[root_side].clone() })
}

/// A join's other side hangs from `plan`'s root ([`attach_plan`]): a walk from its end of the joint, the order a walk from the root
/// meets its parts in, works out each part's CFrame through the joints (its WeldConstraints that never took their parts' relative
/// CFrame take it first) and places those not where they put it, as settling the joined assembly from its root would; the rest of
/// the assembly keeps its paths and has nothing to place. The joined component is settled, its root known.
fn attach(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, found: &Rc<Component>, plan: Attach, roots: Option<KeptRoots>) {
    // (the hanging side's parts, each with its parent's index and the joint to it)
    let mut order: Vec<(InstanceId, usize, InstanceId)> = vec![(plan.to, usize::MAX, plan.joint)];
    {
        let links = found.links.borrow();
        let mut seen: FxHashSet<InstanceId> = FxHashSet::default();
        seen.insert(plan.from);
        seen.insert(plan.to);
        let mut index = 0;
        while index < order.len() {
            step();
            let part = order[index].0;
            for &(link, other) in links.get(&part).map(Vec::as_slice).unwrap_or_default() {
                if seen.insert(other) {
                    order.push((other, index, link));
                }
            }
            index += 1;
        }
    }
    let welds: Vec<InstanceId> = {
        let links = found.links.borrow();
        order
            .iter()
            .flat_map(|&(part, ..)| links.get(&part).map(Vec::as_slice).unwrap_or_default().iter().map(|&(link, _)| link))
            .filter(|&link| setup.kind(state.dom.at(link).class) == Kind::WeldConstraint && !weld_valid(state, setup, link))
            .collect()
    };
    for weld in welds {
        derive_weld(state, reflection, setup, weld);
    }
    let mut places: Vec<Affine3A> = Vec::with_capacity(order.len());
    for &(_, parent, link) in &order {
        places.push(if parent == usize::MAX {
            plan.from_place * across(state, reflection, setup, link, plan.from)
        } else {
            places[parent] * across(state, reflection, setup, link, order[parent].0)
        });
    }
    for (index, &(part, ..)) in order.iter().enumerate() {
        let target = places[index];
        if cframe_of(state, setup, part) != target {
            place(state, reflection, hooks, setup, part, &target);
        }
    }
    if found.anchored.borrow().is_empty() {
        found.best.set(Some(plan.root));
    }
    found.settled.set(true);
    found.derived.set(true);
    // (the side that kept its roots keeps its parts' assemblies; the hung side's parts join the assembly of its end)
    if let Some(mut kept) = roots
        && let Some(assembly) = kept.assembly(plan.from)
    {
        kept.joined.extend(order.iter().map(|&(part, ..)| (part, assembly)));
        kept.sizes[assembly as usize] += order.len() as isize;
        *found.roots.borrow_mut() = Some(kept);
    }
}

/// The work clock's price of a link change of `parts` (an Enabled write that linked or unlinked them, an Anchored write of a part
/// that links others), as a client spends it (cost.rs LINK_CHANGED, LINK_FRAME, link_assembly): each change, the frame's first,
/// and the first of each assembly in the frame, each part of it ([`mark_component`]: the assemblies a client keeps, as they are
/// after the change). Each assembly's parts are marked together when it is charged, so an assembly the frame's changes split or
/// joined is charged once, and parts joined to one charged earlier in the frame are charged alone. `ends` and `starts`: whether it
/// ended a link and whether it started one; the frame's first change that ends a link, when it is not the frame's first change,
/// its second that ends one before any starts one, and its first that starts one after one ended one (less when one started
/// before), cost more (cost.rs LINK_SPLIT_FIRST, LINK_SPLIT_AGAIN, LINK_REJOINED, LINK_REJOINED_AFTER_JOIN), whichever assemblies
/// they change. Its reads then owe the body's working out ([`pay_body`]). A write that ended or started several links at once pays
/// for each beyond its first, each further piece holding no anchored part that it split off or joined, and each link it started
/// between two parts another of its links joins (cost.rs links_more, [`Change`]). Links between two anchored parts, each an
/// assembly of its own, change no assembly: a write whose links all are pays the changes alone, nothing for the frame or the
/// assemblies, and marks nothing; so does a single link that another joint between the same two parts keeps ([`parallel_links`]),
/// but for the last of them to name the pair ending, which pays LINK_KEPT_PARALLEL for each it keeps besides (a client picks the
/// link again then), and links that close or open cycles among parts none of which is anchored ([`Shape`]). The parts a change
/// gives another root and the cycles it closes or opens in an assembly holding an anchored part pay their prices too
/// (cost.rs link_rerooted, link_cycles; split_pieces' parts beyond each piece's first for a write ending several links). While [`Joints::unpriced`] is positive (UnjoinFromOutsiders' removals, whose UNJOIN_REMOVED holds each
/// change's flat prices: LINK_CHANGED, LINK_SPLIT_FIRST, LINK_SPLIT_AGAIN and LINK_REJOINED) a change that ends a single link
/// charges the rest: the frame's first change, each assembly's first change and each part it marks, and each further link and piece
/// (LINK_FRAME, link_assembly, links_more), the marks and the reads owed kept as ever, as a client's call pays each split's
/// assembly price as the same Welds' Parent = nil in a loop does (Studio 0.747, three sessions, the geometric mean of their
/// medians: 300 and 1,000 listed anchored parts, each welded to an unanchored part of its own, the call 2.0 and 6.4 ms, the loop
/// 1.6 and 4.8 ms; r-engine reads x0.86 to x1.03 and x0.82 to x1.23 at 100 to 3,000, where each fresh assembly's 5 us read x2.0 to
/// x3.1). A removal that ends several links at once (a joint carrying others, whose pieces each pay their assembly's price) pays
/// every link price, as the same Parent write does.
fn charge_link(state: &mut State, reflection: &Reflection, setup: &Setup, parts: &[InstanceId], change: Change) {
    let Change { ends, starts, links, joined, rigid, joint, parallel, shape } = change;
    let flat = state.joints.unpriced == 0 || links > 1;
    let mut work = if flat { crate::cost::LINK_CHANGED } else { 0.0 };
    // (a single link between two parts that other joints link as well: a client re-picks the link only when the last made of them
    // ends, walking the others; any other ends or starts as a change between anchored parts does, no assembly changing)
    let kept = match (joint, parts) {
        (Some((joint, order)), &[first, second]) if links == 1 && !rigid => parallel_links(&state.joints, joint, order, [first, second]),
        _ => None,
    };
    // (a link closing or opening a cycle among parts none of which is anchored changes no assembly either)
    if rigid || shape.free_cycle || kept.is_some_and(|(_, later)| starts || later) {
        work += crate::cost::links_more(links.saturating_sub(1), 0, 0);
        state.sched.charge(work);
        crate::boundary::add_cost(work);
        return;
    }
    if let Some((others, _)) = kept {
        work += others as f64 * crate::cost::LINK_KEPT_PARALLEL;
    }
    let first = link_frame(&mut state.joints, state.sched.frame);
    if first {
        work += crate::cost::LINK_FRAME;
    }
    let joints = &mut state.joints;
    // (a later change of an assembly the frame changed before: its parts were marked, all of them, or for a join some; cost.rs
    // LINK_SPLIT_LATER, LINK_REJOINED_LATER, LINK_JOINED_LATER)
    let marked = parts.iter().filter(|part| joints.marked.contains_key(part)).count();
    let later = !first && marked > 0;
    if ends {
        let later = later && marked == parts.len();
        if flat && !first && joints.splits == 0 {
            work += crate::cost::LINK_SPLIT_FIRST;
        } else if flat && joints.splits == 1 && (joints.joins == 0 || later) {
            work += crate::cost::LINK_SPLIT_AGAIN;
        } else if flat && joints.splits == 2 && (joints.joins == 0 || later) {
            work += crate::cost::LINK_SPLIT_THIRD;
        } else if flat && later {
            work += crate::cost::LINK_SPLIT_LATER;
        }
        joints.splits += 1;
    }
    if starts {
        if joints.splits > 0 && !joints.rejoined {
            if flat {
                work += if joints.joins == 0 { crate::cost::LINK_REJOINED } else { crate::cost::LINK_REJOINED_AFTER_JOIN };
            }
            joints.rejoined = true;
        } else if flat && later {
            work += if marked == parts.len() { crate::cost::LINK_REJOINED_LATER } else { crate::cost::LINK_JOINED_LATER };
        }
        joints.joins += 1;
    }
    if links > 1 {
        let (pieces, piece_parts) = if ends { split_pieces(state, reflection, setup, parts) } else { (joined.saturating_sub(1), 0) };
        work += crate::cost::links_more(links - 1, pieces, parallel) + crate::cost::link_rerooted(piece_parts, true, true);
    }
    work += crate::cost::link_rerooted(shape.rerooted, ends, shape.anchored) + crate::cost::link_cycles(shape.cycles, ends);
    // (a part met again is marked: its assembly is not charged twice)
    for &part in parts {
        state.joints.owed.insert(part);
        if let Some(marked) = mark_component(state, reflection, setup, part) {
            work += crate::cost::link_assembly(marked.parts, marked.free, marked.anchored);
        }
    }
    state.sched.charge(work);
    crate::boundary::add_cost(work);
}

/// A link change [`charge_link`] prices: whether it ended links and whether it started them; how many links reaching a part in a
/// world it ended or started (one write's, at once) and, of links it started, how many unanchored parts in a world it joined that no
/// other link held (each a piece of its own until then); whether each of those links is between two anchored parts; the joint of a
/// change of one link, when known; of the links one write started between parts that were in the world, how many link two
/// parts another of them links; and what it did to the assemblies ([`Shape`]).
#[derive(Clone, Copy, Default)]
struct Change {
    ends: bool,
    starts: bool,
    links: usize,
    joined: usize,
    rigid: bool,
    joint: Option<(InstanceId, u64)>,
    parallel: usize,
    shape: Shape,
}

/// The joints other than `joint` that link `parts` to each other now (parallel joints, [`Joints::pairs`]): how many, and whether one
/// of them named the pair after `joint` did (`order`, its [`pair_order`] when the change began). None when no other joint links them.
/// A few map lookups, however many joints the parts or the pair hold.
fn parallel_links(joints: &Joints, joint: InstanceId, order: u64, parts: [InstanceId; 2]) -> Option<(usize, bool)> {
    let (count, later) = match joints.pairs.get(&pair_key(parts))? {
        PairLinks::One(_, other) if *other == joint => return None,
        PairLinks::One(was, _) => (1, *was > order),
        PairLinks::Many(many) => (many.len() - usize::from(many.get(&order) == Some(&joint)), many.keys().next_back().is_some_and(|&last| last > order)),
    };
    (count > 0).then_some((count, later))
}

/// `joint` with its [`pair_order`] now, for a [`Change`] of its link; None when it is not indexed.
fn ordered(joints: &Joints, joint: InstanceId) -> Option<(InstanceId, u64)> {
    joints.indexed.get(&joint).map(|entry| (joint, pair_order(entry)))
}

/// The pieces a write that ended several links split off that hold no anchored part, which pay [`crate::cost::LINK_PIECE`] each
/// ([`charge_link`]): of the components `parts` are in after it (each part's kept one, else a walk's; one alone a piece of its own),
/// those holding no anchored part, but one; a piece the frame had not changed pays its assembly's price too
/// ([`crate::cost::link_assembly`]). With the parts of those pieces beyond each one's first, but the largest piece's (the side that
/// keeps its root, when none of them holds an anchored part), which pay [`crate::cost::LINK_PIECE_PART`] each. The same however the
/// components are kept.
fn split_pieces(state: &State, reflection: &Reflection, setup: &Setup, parts: &[InstanceId]) -> (usize, usize) {
    let mut kept: FxHashSet<*const Component> = FxHashSet::default();
    let mut walked: FxHashSet<InstanceId> = FxHashSet::default();
    let (mut pieces, mut beyond, mut largest) = (0usize, 0usize, 0usize);
    for &part in parts {
        if walked.contains(&part) {
            continue;
        }
        let (free, size) = match state.joints.components.get(&part) {
            Some(found) => {
                if !kept.insert(Rc::as_ptr(found)) {
                    continue;
                }
                (found.anchored.borrow().is_empty(), found.links.borrow().len())
            }
            None => match walk_component(state, reflection, setup, part) {
                Some(found) => {
                    walked.extend(found.links.borrow().keys().copied());
                    (found.anchored.borrow().is_empty(), found.links.borrow().len())
                }
                None => {
                    walked.insert(part);
                    (!anchored(state, setup, part), 1)
                }
            },
        };
        if free {
            pieces += 1;
            beyond += size - 1;
            largest = largest.max(size - 1);
        }
    }
    (pieces.saturating_sub(1), beyond - largest)
}

/// The frame's link changes are `frame`'s: whether they were another's until now (the marks and owed reads go with them).
fn link_frame(joints: &mut Joints, frame: u64) -> bool {
    if joints.link_frame == Some(frame) {
        return false;
    }
    joints.link_frame = Some(frame);
    joints.marked.clear();
    joints.owed.clear();
    (joints.splits, joints.joins, joints.rejoined) = (0, 0, false);
    true
}

/// Marks the parts of the assembly of `part` as a client keeps it as changed in the frame, together; how many of them were not
/// marked yet, when `part` was not: all of them, or, when the change joined parts to an assembly changed earlier in the frame, those
/// that joined it (a client's later change in the frame does not rebuild the assembly again for them: Studio 0.747, a leaf of a star
/// of 10,000 whose weld was disabled a frame before enabled after another leaf's 15.6 us, at 1,000 6.2).
/// They are found by a walk from `part` through the parts not marked (its kept component's links, else the walks' edges): an
/// assembly's parts are marked together, so these
/// are the parts that joined it since, and the walk costs them, not the assembly (it collected every part of the component: an
/// assembly built a weld at a time in a frame cost host time with the square of its parts). Parts not marked that one write joined to
/// it at several places are charged as pieces of their own. The walk stops at a link between two anchored parts (each the root of an
/// assembly of its own) and, once it has met an anchored part, at each other anchored part it meets through unanchored ones (the root
/// of another assembly: Studio 0.747, 2026-11-25, two anchored hubs of 1,000 leaves each, one unanchored part welded to both: a leaf
/// of each changed in turn costs 88 and 69 us, where unbridged hubs' cost 73 and 60), counting those links. An assembly charged
/// earlier in the frame that the walk meets still says whether its parts are anchored.
fn mark_component(state: &mut State, reflection: &Reflection, setup: &Setup, part: InstanceId) -> Option<Marked> {
    if state.joints.marked.contains_key(&part) {
        return None;
    }
    state.joints.marked.insert(part, false);
    let mut found = vec![part];
    let start_fixed = anchored(state, setup, part);
    // (whether none of its parts is anchored, whether it met an anchored part, the links it stopped at)
    let (mut free, mut rooted, mut across) = (!start_fixed, start_fixed, 0usize);
    let mut others: Vec<InstanceId> = Vec::new();
    let mut index = 0;
    while index < found.len() {
        let at = found[index];
        others.clear();
        match state.joints.components.get(&at) {
            Some(kept) => others.extend(kept.links.borrow().get(&at).map(Vec::as_slice).unwrap_or_default().iter().map(|&(_, other)| other)),
            None => others.extend(edges(state, reflection, setup, at).into_iter().map(|(_, other)| other)),
        }
        let fixed = anchored(state, setup, at);
        for &other in &others {
            let other_fixed = anchored(state, setup, other);
            match state.joints.marked.get(&other) {
                // (met already, in this walk or in an assembly charged earlier in the frame, which is this one's when the walk has
                // met no anchored part yet: its anchoring holds for this one)
                Some(&held) => {
                    if !rooted {
                        free &= !held && !other_fixed;
                        rooted = held || other_fixed;
                    }
                }
                None if other_fixed && (fixed || rooted) => across += 1,
                None => {
                    state.joints.marked.insert(other, false);
                    free &= !other_fixed;
                    rooted |= other_fixed;
                    found.push(other);
                }
            }
        }
        index += 1;
    }
    if !free {
        for &found in &found {
            state.joints.marked.insert(found, true);
        }
    }
    Some(Marked { parts: found.len(), free, anchored: across })
}

/// What [`mark_component`] marked: how many parts, whether none of them is anchored, and how many links its anchored parts have to
/// other anchored parts (each an assembly of its own, which the walk stops at).
#[derive(Clone, Copy)]
struct Marked {
    parts: usize,
    free: bool,
    anchored: usize,
}

/// The parts whose assemblies an Anchored write of `part` (of the kept component `found`) changes, for [`charge_link`]: the part,
/// and when it is anchored now, the first anchored part it links, whose assembly it was in (a walk from it stops short of that one
/// now, as it stops at each link between two anchored parts).
fn reanchored_parts(state: &State, setup: &Setup, found: &Component, part: InstanceId) -> Vec<InstanceId> {
    let mut parts = vec![part];
    if anchored(state, setup, part) {
        let links = found.links.borrow();
        parts.extend(links.get(&part).map(Vec::as_slice).unwrap_or_default().iter().map(|&(_, other)| other).find(|&other| anchored(state, setup, other)));
    }
    parts
}

/// A part's Anchored changed: its assemblies settle from their roots, and the work clock charges each other part whose assembly
/// root, or that root's anchoring, the write changed, and each joint linking the part (cost.rs joints_reanchored), beyond the
/// write, and the link change ([`charge_link`]). `before`: the part's component's assemblies as they were, when they were kept;
/// else they are worked out again with its Anchored read the other way. `settled`: whether its component was settled before the
/// write. A part whose links all go to one anchored part (a leaf of an anchored part, as a client's leaf, costs it the same at any
/// size) changes no other part's root: in a settled component it alone is placed, when unanchored, and no tree is worked out.
fn reanchored(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, part: InstanceId, before: Option<Rc<Assemblies>>, settled: bool) {
    let found = component(state, reflection, setup, part);
    // (a part whose links all go to one anchored part: anchored, it leaves that part's assembly for one of its own, as a split does;
    // unanchored, it joins it. Read from its links, as kept or walked alike)
    let leaf = found.as_ref().is_some_and(|found| one_anchored_neighbour(state, setup, found, part));
    let fixed = anchored(state, setup, part);
    let change = Change { ends: leaf && fixed, starts: leaf && !fixed, ..Change::default() };
    if let Some(found) = &found
        && settled
        && leaf_reanchored(state, reflection, hooks, setup, found, part)
    {
        let links = state.joints.by_part.get(&part).map_or(0, |list| list.linking);
        let work = crate::cost::joints_reanchored(0, links);
        if work > 0.0 {
            state.sched.charge(work);
            crate::boundary::add_cost(work);
        }
        let parts = reanchored_parts(state, setup, found, part);
        charge_link(state, reflection, setup, &parts, change);
        return;
    }
    let before = before.or_else(|| found.as_ref().map(|found| assemblies_of(state, reflection, setup, found, part, Some(part), false)));
    settle_from_roots(state, reflection, hooks, setup, &[part]);
    match &found {
        Some(found) => {
            let parts = reanchored_parts(state, setup, found, part);
            charge_link(state, reflection, setup, &parts, change);
        }
        None => lone_reanchored(state, reflection, setup, part),
    }
    let (Some(found), Some(before)) = (found, before) else { return };
    let after = assemblies_of(state, reflection, setup, &found, part, None, true);
    let mut looked: FxHashSet<InstanceId> = FxHashSet::default();
    let mut changed = 0usize;
    for tree in [&before, &after] {
        let Some((assembly, ..)) = tree.of(part) else { continue };
        for node in &assembly.nodes {
            if node.part != part && looked.insert(node.part) && before.root_of(state, setup, node.part, Some(part)) != after.root_of(state, setup, node.part, None) {
                changed += 1;
            }
        }
    }
    let links = state.joints.by_part.get(&part).map_or(0, |list| list.linking);
    let work = crate::cost::joints_reanchored(changed, links);
    if work > 0.0 {
        state.sched.charge(work);
        crate::boundary::add_cost(work);
    }
}

/// An Anchored write of `part`, which links no other part (no joint, or none that links): a client rebuilds its assembly of one as a
/// link change does, so a part in a world pays a link change's prices ([`charge_link`]: the frame's first, the part's assembly's first
/// in the frame, each change). Studio 0.747, a headless playing client, two sessions (the geometric mean of their medians, beyond the
/// same part's CastShadow written in turn): a lone part's Anchored written at a frame's start 41.6 us more, then in turn 5.1, 3.3 and
/// 2.6 us more, 2.1 us more each in a loop of 50, an anchored part's alike (where r-engine charged the write's price alone); a part in no
/// world as its CastShadow.
fn lone_reanchored(state: &mut State, reflection: &Reflection, setup: &Setup, part: InstanceId) {
    if world_of(state, reflection, setup, part).is_some() {
        charge_link(state, reflection, setup, &[part], Change::default());
    }
}

/// An Anchored write of `part` in the settled component `found` whose links all go to one anchored part: the write changes no other
/// part's root (anchored, the part is an assembly of its own, nothing hanging from it; unanchored, it hangs from that part alone), so
/// the part, unanchored, is placed where its first joint in that part's list puts it from that part, as settling the component
/// would, and nothing else moves. False (nothing done) for any other part.
/// Whether every link of `part` in `found` goes to one other part, which is anchored (a leaf of an anchored part).
fn one_anchored_neighbour(state: &State, setup: &Setup, found: &Component, part: InstanceId) -> bool {
    let links = found.links.borrow();
    let Some(list) = links.get(&part) else { return false };
    let Some(&(_, neighbour)) = list.first() else { return false };
    neighbour != part && list.iter().all(|&(_, other)| other == neighbour) && anchored(state, setup, neighbour)
}

fn leaf_reanchored(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, found: &Rc<Component>, part: InstanceId) -> bool {
    let (joint, neighbour) = {
        let links = found.links.borrow();
        let Some(list) = links.get(&part) else { return false };
        let Some(&(_, neighbour)) = list.first() else { return false };
        if neighbour == part || list.iter().any(|&(_, other)| other != neighbour) || !anchored(state, setup, neighbour) || !found.derived.get() {
            return false;
        }
        // (the joint a walk from that part takes to it: the first in its list)
        let first = list.iter().map(|&(joint, _)| joint).min_by_key(|&joint| state.joints.indexed_place(joint, neighbour));
        let Some(first) = first else { return false };
        (first, neighbour)
    };
    if !anchored(state, setup, part) {
        let target = cframe_of(state, setup, neighbour) * (Affine3A::IDENTITY * across(state, reflection, setup, joint, neighbour));
        if cframe_of(state, setup, part) != target {
            place(state, reflection, hooks, setup, part, &target);
        }
    }
    found.settled.set(true);
    true
}

fn note_batch_write(state: &mut State, id: InstanceId, before: Affine3A) {
    if !state.joints.batch_parts.iter().any(|&(part, _)| part == id) {
        state.joints.batch_parts.push((id, before));
    }
}

/// A CFrame write that stored the value the part already had (instance::raw_set). Inside a
/// Model:PivotTo / ScaleTo batch it still counts as written: PivotTo writing an assembly's root
/// where it is settles the assembly from that root.
#[inline]
pub fn written_unchanged(state: &mut State, reflection: &Reflection, id: InstanceId, name: NameId) {
    if state.joints.batch == 0 || state.joints.quiet > 0 {
        return;
    }
    let Some(setup) = setup_of(state) else { return };
    if name != setup.cframe || !reflection.class(state.dom.at(id).class).is_a(setup.base_part) {
        return;
    }
    let before = cframe_of(state, &setup, id);
    note_batch_write(state, id, before);
}

/// A part's CFrame was set (it was at `before`): its assembly's root moves as the part moved and
/// the rest follows from the root through the joints (as Roblox derives an assembly's parts from
/// its root: nothing drifts however often it moves). The work clock charges each part carried and,
/// but for BulkMoveTo's moves, each joint between the assembly and another (cost.rs assembly_moved).
fn part_moved(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, part: InstanceId, before: Affine3A) {
    ensure_scanned(state, reflection, setup);
    if !state.joints.by_part.contains_key(&part) {
        return;
    }
    let unsettled = state.joints.unsettled.take();
    let Some(found) = component(state, reflection, setup, part) else { return };
    let tree = assemblies_of(state, reflection, setup, &found, part, None, true);
    let Some((assembly, index, node)) = tree.of(part) else { return };
    let carried = match node {
        _ if assembly.nodes.len() < 2 => 0,
        0 => carry(state, reflection, hooks, setup, assembly, Anchor::Root, false),
        node => carry(state, reflection, hooks, setup, assembly, Anchor::Moved(node, before), false),
    };
    // (the moved assembly is where its joints put it now, when the part written is; the others are as they were before the write)
    if tree.list.len() == 1 || unsettled == Some(part) {
        found.settled.set(true);
    }
    refresh_centres(state, setup, &found);
    let across = if state.joints.bulk > 0 { 0 } else { tree.across[index] as usize };
    let work = crate::cost::assembly_moved(carried, across);
    if work > 0.0 {
        state.sched.charge(work);
        crate::boundary::add_cost(work);
    }
}

/// The order a client takes up a subtree a Parent write moved, `root` the moved instance (Studio 0.748, a playing client and its
/// server, through the lists of active joints: tools/parity/probes/unjoin_from_outsiders.luau section 6): `root` first, then
/// the rest from the bottom up, each instance after its own descendants, children in their order (of a Folder holding `[x2,
/// Sub [x3]]`: the Folder, x2, x3, Sub). This is neither Dom::descendants' order (each instance before its descendants) nor
/// Dom::spread_home's (which takes the last child first), and it matters: it is the order joints leave and join their parts'
/// lists. The walk does not go below an instance `stop` marks (it takes that instance itself up).
pub(crate) fn taken_up(state: &State, root: InstanceId, stop: impl Fn(&State, InstanceId) -> bool) -> Vec<InstanceId> {
    let mut order = vec![root];
    if stop(state, root) {
        return order;
    }
    // (each instance on the way down, with the next of its children to go into)
    let mut path = vec![(root, 0usize)];
    while let Some(&(node, next)) = path.last() {
        match state.dom.children_of(node).slice().get(next).copied() {
            Some(child) => {
                if let Some(top) = path.last_mut() {
                    top.1 += 1;
                }
                if stop(state, child) {
                    order.push(child);
                } else {
                    path.push((child, 0));
                }
            }
            None => {
                path.pop();
                if node != root {
                    order.push(node);
                }
            }
        }
    }
    order
}

/// The parts whose assemblies a Parent write of `id` may have joined or split ([`Joints::regrouped`], [`Joints::regroups`]): each
/// part it carries and the parts its indexed joints name, and the parts of each joint it carries.
#[doc(hidden)]
pub fn moved_regroup(state: &mut State, reflection: &Reflection, setup: &Setup, id: InstanceId) {
    let mut nodes = vec![id];
    nodes.extend(state.dom.descendants(id));
    let mut found = Vec::new();
    for node in nodes {
        let class = state.dom.at(node).class;
        if setup.kind(class) != Kind::Other {
            found.extend(parts_of(state, setup, node).into_iter().flatten());
        } else if reflection.class(class).is_a(setup.base_part) {
            found.push(node);
            if let Some(list) = state.joints.by_part.get(&node) {
                for &joint in list.slots.iter().flatten() {
                    found.extend(parts_of(state, setup, joint).into_iter().flatten());
                }
            }
        }
    }
    state.joints.regrouped.extend(found);
}

#[doc(hidden)]
pub fn moved_home(state: &mut State, reflection: &Reflection, hooks: &Hooks, id: InstanceId, old_parent: Option<InstanceId>, new_parent: Option<InstanceId>) {
    let Some(setup) = setup_of(state) else { return };
    let home = |state: &State, node: InstanceId| {
        let class = state.dom.at(node).class;
        if reflection.class(class).is_a(setup.world_root) || Some(class) == setup.joints_service {
            Some(node)
        } else {
            joint_home(state, node)
        }
    };
    let old_home = old_parent.and_then(|parent| home(state, parent));
    let new_home = new_parent.and_then(|parent| home(state, parent));
    let open = state.joints.quiet == 0 && state.joints.batch == 0;
    // (the links that start: taken with the homes the write logged, and from the joints it carries that are indexed now)
    let mut started: Vec<(InstanceId, [InstanceId; 2])> = Vec::new();
    let entering = new_home.is_some_and(|world| old_home != Some(world));
    if old_home.is_some() && old_home != new_home && open {
        left_world(state, reflection, &setup, entering.then_some(&mut started));
    }
    if old_home.is_some() && new_home.is_none() {
        left_every_world(state, id);
    }
    let Some(world) = new_home.filter(|_| entering) else { return };
    scan_and_take(state, reflection, &setup, open.then_some(&mut started));
    let mut seeds = Vec::new();
    // (the joints it carries and its parts that joints name: each link it makes has one of them; and how many of those joints it
    // brings into this world. A client spends on a Glue brought in what it spends on a Weld: Studio 0.748, a Folder of 10,000
    // disabled Glue or Welds parented back into the Workspace 1.69 to 1.77 us and 1.68 to 1.75 us a joint)
    let mut moved: Vec<InstanceId> = Vec::new();
    let mut entered = 0usize;
    let mut nodes = vec![id];
    nodes.extend(state.dom.descendants(id));
    for node in nodes {
        let class = state.dom.at(node).class;
        let kind = setup.kind(class);
        if kind != Kind::Other {
            let flips = reindex(state, reflection, &setup, node, false);
            match clean_flip(&flips) {
                Some((first, second, true)) if open => started.push((node, [first, second])),
                _ => drop_flipped(&mut state.joints, &flips),
            }
            if kind.rigid() {
                seeds.extend(parts_of(state, &setup, node).into_iter().flatten());
            }
            moved.push(node);
            entered += usize::from(joint_home(state, node) == Some(world));
        } else if reflection.class(class).is_a(setup.base_part) && state.joints.by_part.contains_key(&node) {
            seeds.push(node);
            moved.push(node);
        }
    }
    // (the lists of active joints, as a client takes the subtree up: none when it carries no joint and no part a joint names, the
    // joints the dom logged then catching up at the next read, ensure_scanned)
    let listed = if moved.is_empty() { 0.0 } else { relist_moved(state, reflection, &setup, id, old_parent, old_home) };
    if state.joints.quiet > 0 {
        return;
    }
    if state.joints.batch > 0 {
        state.joints.batch_seeds.extend(seeds);
        let work = crate::cost::joints_entering(0, 0, entered) + listed;
        if work > 0.0 {
            state.sched.charge(work);
            crate::boundary::add_cost(work);
        }
        return;
    }
    if listed > 0.0 {
        state.sched.charge(listed);
        crate::boundary::add_cost(listed);
    }
    // (one link that starts joins as an enabled joint's does, when the write first meets its component. Of several, when they join
    // kept components larger than they are many, the one to the largest is that link, the others joining in turn first: the parts they
    // join hang from it, placed in the order a settle of the whole would place them (the larger side is settled and keeps its paths),
    // or, when they touch that component too, the joined components settle; else their components are walked again, as a link joined
    // costs about what a part walked does, and a Model of welded parts brings its links in with it)
    // (whether the links close cycles among free parts, or put pieces back on an anchored part: their price, entering_price)
    let shape = started_shape(state, reflection, &setup, &started);
    let mut single = None;
    let hold = started.len() == 1;
    match started.as_slice() {
        [] => {}
        &[link] => single = Some(link),
        links => {
            let mut touched: FxHashSet<*const Component> = FxHashSet::default();
            let (mut kept, mut largest) = (0usize, (0usize, 0usize));
            for (index, (_, parts)) in links.iter().enumerate() {
                for part in parts {
                    if let Some(found) = state.joints.components.get(part)
                        && touched.insert(Rc::as_ptr(found))
                    {
                        kept += found.size();
                        largest = largest.max((found.size(), usize::MAX - index));
                    }
                }
            }
            if kept > links.len() {
                let bridge = usize::MAX - largest.1;
                join_started(state, &setup, links, bridge);
                single = Some(links[bridge]);
            } else {
                for &(_, parts) in links {
                    drop_flipped(&mut state.joints, &[Some((parts[0], true)), Some((parts[1], true))]);
                }
            }
        }
    }
    // (the components done, held so none is freed and its address taken by another)
    let mut done: (Vec<Rc<Component>>, FxHashSet<*const Component>) = Default::default();
    let finish = |state: &State, done: &mut (Vec<Rc<Component>>, FxHashSet<*const Component>), part: InstanceId| {
        if let Some(found) = state.joints.components.get(&part)
            && done.1.insert(Rc::as_ptr(found))
        {
            done.0.push(found.clone());
        }
    };
    for &seed in &seeds {
        if !is_part(state, reflection, &setup, seed) || state.joints.components.get(&seed).is_some_and(|found| done.1.contains(&Rc::as_ptr(found))) {
            continue;
        }
        if let Some((joint, parts)) = single {
            let touched = |part: InstanceId| part == seed || state.joints.components.get(&part).is_some_and(|found| state.joints.components.get(&seed).is_some_and(|other| Rc::ptr_eq(found, other)));
            if touched(parts[0]) || touched(parts[1]) {
                single = None;
                // (settled from its roots when it cannot hang one side from the other's, from the part the write met first)
                let ends: Vec<InstanceId> = std::iter::once(seed).chain(parts_of(state, &setup, joint).into_iter().flatten()).collect();
                link_started(state, reflection, hooks, &setup, joint, parts, &ends, hold);
                finish(state, &mut done, parts[0]);
                continue;
            }
        }
        // (a component the write left as it was, settled, has nothing to place)
        if !state.joints.components.get(&seed).is_some_and(|found| found.settled.get() && found.derived.get()) {
            settle_from_roots(state, reflection, hooks, &setup, &[seed]);
        }
        finish(state, &mut done, seed);
    }
    if let Some((joint, parts)) = single {
        let ends: Vec<InstanceId> = parts_of(state, &setup, joint).into_iter().flatten().collect();
        link_started(state, reflection, hooks, &setup, joint, parts, &ends, hold);
    }
    entering_price(state, reflection, &setup, &moved, entered, shape);
}

/// What a Parent write into a world spends on joints, beyond the instances it carries (`moved`: the joints it carries and its parts
/// that joints name, in the order it meets them; `entered`: the joints it brings into the world): each joint in a world it looks at
/// (cost.rs JOINT_LOOKED_AT; the joints in each part's list it carries, and each joint it carries or that links a part it carries,
/// at its part that stays), each link it makes (JOINT_LINKED), each joint it brings in (JOINT_ENTERED), and, when it makes a link, what a
/// client spends on a link change ([`charge_link`]: the frame's first, the first of each assembly in it, each part of it), as a client's
/// Parent write that links does (Studio 0.747, a weld parented back under its leaf of a star of 10,000 parts 920 us at a frame's start
/// and 22 us later, the leaf parented back 933 and 17, where its weld enabled costs 954 and 16; at 1,000 115 and 8, 112 and 9). A write
/// that makes several links reaching parts that were in the world pays for each beyond the first and for each unanchored part it
/// joins that no other link held ([`Change`]).
fn entering_price(state: &mut State, reflection: &Reflection, setup: &Setup, moved: &[InstanceId], entered: usize, shape: Shape) {
    let carried: FxHashSet<InstanceId> = moved.iter().copied().collect();
    let (mut looked, mut made, mut reaching, mut rigid) = (0usize, 0usize, 0usize, true);
    // (the parts of the links it made that were in the world already, and a part of each link among the parts it carries; how many
    // links reach a part that was there, and whether each of those is between two anchored parts)
    let (mut placed, mut new): (Vec<InstanceId>, Vec<InstanceId>) = (Vec::new(), Vec::new());
    // (the last joint whose link reaches a part that was there, and the links it made between two such parts, by pair)
    let mut last = None;
    let mut pairs: FxHashMap<[InstanceId; 2], usize> = FxHashMap::default();
    for &node in moved {
        let joints = &state.joints;
        if setup.kind(state.dom.at(node).class) != Kind::Other {
            if joint_home(state, node).is_some() {
                let [first, second] = parts_of(state, setup, node);
                for part in [first, second.filter(|&second| Some(second) != first)].into_iter().flatten() {
                    looked += usize::from(!carried.contains(&part) && world_of(state, reflection, setup, part).is_some());
                }
            }
            if let Some(pair) = linked_pair(joints, node) {
                made += 1;
                if pair.iter().any(|part| !carried.contains(part)) {
                    reaching += 1;
                    rigid &= pair.iter().all(|&part| anchored(state, setup, part));
                    last = Some(node);
                    if pair.iter().all(|part| !carried.contains(part)) {
                        *pairs.entry(if pair[0] < pair[1] { pair } else { [pair[1], pair[0]] }).or_default() += 1;
                    }
                }
                for part in pair {
                    if carried.contains(&part) {
                        new.push(part);
                    } else {
                        placed.push(part);
                    }
                }
            }
            continue;
        }
        let Some(list) = joints.by_part.get(&node) else { continue };
        if world_of(state, reflection, setup, node).is_none() {
            continue;
        }
        looked += list.homed;
        // (each link of it by a joint it does not carry: once, at its end it carries, or at Part0's end when it carries both)
        for joint in list.linking() {
            let Some(entry) = joints.indexed.get(&joint).filter(|_| !carried.contains(&joint)) else { continue };
            let other = if entry.parts[0] == Some(node) { entry.parts[1] } else { entry.parts[0] };
            let Some(other) = other else { continue };
            if !carried.contains(&other) {
                looked += 1;
                made += 1;
                reaching += 1;
                rigid &= anchored(state, setup, node) && anchored(state, setup, other);
                last = Some(joint);
                placed.push(other);
            } else if entry.parts[0] == Some(node) {
                made += 1;
                new.push(node);
            }
        }
    }
    let work = crate::cost::joints_entering(looked, made, entered);
    if work > 0.0 {
        state.sched.charge(work);
        crate::boundary::add_cost(work);
    }
    // (a link to a part the write found in the world changes that part's assembly, as a link change does; links among the parts it
    // carries make new assemblies, priced by their joints alone, as a client's Model of welded pairs entering costs it 3.1 us a weld
    // beyond its parts, and mark them as changed in the frame, so a later link change of them pays a later change's price)
    if !placed.is_empty() {
        // (the unanchored parts it linked that no other link held: each was a piece of its own)
        let mut linked: FxHashMap<InstanceId, usize> = FxHashMap::default();
        for &part in &placed {
            *linked.entry(part).or_default() += 1;
        }
        let joints = &state.joints;
        let joined = linked.iter().filter(|&(part, &links)| joints.by_part.get(part).is_some_and(|list| list.linking == links) && !anchored(state, setup, *part)).count();
        // (links between two parts another of its links joins cost a client more each: Studio 0.747, N Welds between two parts in a
        // Folder parented back)
        let parallel = pairs.values().map(|count| count - 1).sum();
        let joint = if reaching == 1 { last.and_then(|joint| ordered(&state.joints, joint)) } else { None };
        charge_link(state, reflection, setup, &placed, Change { ends: false, starts: true, links: reaching, joined, rigid, joint, parallel, shape });
    }
    if !new.is_empty() {
        link_frame(&mut state.joints, state.sched.frame);
        for part in new {
            mark_component(state, reflection, setup, part);
        }
    }
}

/// A Parent write (Destroy's too) took instances out of the world or JointsService they were in: the links that ended with it end
/// now, each leaving its parts' kept component, split when nothing else links its sides ([`take_homes`]), instead of the
/// components going and being walked again; and the write costs what a client spends on a link change ([`charge_link`], the
/// components counted of the parts still in a world). Studio 0.747, a leaf of a star of 10,000 parts: its weld's Parent set to nil
/// 864 us at a frame's start, the weld destroyed 883, the leaf's Parent set to nil 982 and the leaf destroyed 929, beyond what the
/// write or destroy costs alone; later ones in the frame 15 to 43 us. A write that ends several links pays for each beyond the first
/// that reaches a part still in a world and for each piece it splits off ([`Change`]). `started`: the links the write starts in the
/// world it enters ([`take_homes`]).
fn left_world(state: &mut State, reflection: &Reflection, setup: &Setup, started: Option<&mut Vec<(InstanceId, [InstanceId; 2])>>) {
    let ended = scan_and_take(state, reflection, setup, started);
    if ended.is_empty() {
        return;
    }
    // (the links that ended reaching a part still in a world, and whether each of those is between two anchored parts)
    let placed_at = |part: InstanceId| alive(state, part) && world_of(state, reflection, setup, part).is_some();
    let (mut links, mut rigid, mut last) = (0usize, true, None);
    for &(joint, pair) in &ended {
        if pair.iter().any(|&part| placed_at(part)) {
            links += 1;
            rigid &= pair.iter().all(|&part| alive(state, part) && anchored(state, setup, part));
            last = Some(joint);
        }
    }
    // (links that each joined two parts still in one component: cycles; among parts none of which is anchored no assembly changes;
    // but for those another joint between the same two parts still links: parallel ones)
    let (mut free_cycle, mut cycles) = (links > 1, 0usize);
    if links > 1 {
        let mut walked = Walked::default();
        for (_, pair) in &ended {
            let held = if pair.iter().all(|&part| placed_at(part)) {
                let side = side_of(state, reflection, setup, pair[0], &FxHashSet::default(), &mut walked);
                side.contains(pair[1]).then(|| side.anchored(state, setup))
            } else {
                None
            };
            free_cycle &= held == Some(false);
            cycles += usize::from(held == Some(true) && !state.joints.pairs.contains_key(&pair_key(*pair)));
        }
    }
    let placed: Vec<InstanceId> = ended.into_iter().flat_map(|(_, pair)| pair).filter(|&part| placed_at(part)).collect();
    let joint = if links == 1 { last.and_then(|joint| ordered(&state.joints, joint)) } else { None };
    let shape = Shape { free_cycle, cycles, ..Shape::default() };
    charge_link(state, reflection, setup, &placed, Change { ends: true, starts: false, links, rigid: rigid && links > 0, joint, shape, ..Change::default() });
}

/// The lists of active joints after a Parent write took the subtree of `id` into a world, or from one world into another or into
/// JointsService ([`reparented`]; `old_parent` and `old_home` as they were): an instance at a time, in [`taken_up`]'s order, an
/// instance the walk has not reached yet counting as where it was ([`Moving`]). Each joint it carries joins or leaves its parts'
/// lists as the walk takes it up ([`refresh_attached`]), and so do the joints that name each part it carries, the last named
/// first (Studio 0.748, a part out of the Workspace, or into a WorldModel, and back): only those in a world or JointsService can
/// be active, and of those the ones that become active or are listed now change the lists, the others passed by before the sort;
/// a part in no world (in JointsService), where none of its joints can be active, only takes its active ones out. Then the joints
/// the dom logged catch up ([`list_logged`]), but for those the walk took up, which are as they now are.
///
/// What a playing client spends on it (Studio 0.748; a part with 1,000 or 10,000 Welds or Glue to another moved into a WorldModel
/// of the Workspace and back, into JointsService and back, out of the DataModel and back and into ReplicatedStorage and back, and
/// the Folder holding the joints out of the DataModel and back: Glue as much as Welds): each joint taken out pays what leaving
/// every world pays ([`TakenOut`]); a joint's link is priced with the links ([`entering_price`]). Its price, beyond the write.
fn relist_moved(state: &mut State, reflection: &Reflection, setup: &Setup, id: InstanceId, old_parent: Option<InstanceId>, old_home: Option<InstanceId>) -> f64 {
    let old_world = old_parent.and_then(|parent| {
        if reflection.class(state.dom.at(parent).class).is_a(setup.world_root) { Some(parent) } else { world_of(state, reflection, setup, parent) }
    });
    let order = taken_up(state, id, |_, _| false);
    let returning_part = (old_parent.is_none() && setup.list_modes.is_some() && setup.is_part_class(state.dom.at(id).class)).then_some(id);
    let mut moving = Moving { places: order.iter().enumerate().map(|(place, &node)| (node, place)).collect(),
        at: 0, old_home, old_world, returning_part };
    state.joints.walks += 1;
    let walk = state.joints.walks;
    let stamp = |joints: &mut Joints, joint: InstanceId| {
        if let Some(entry) = joints.indexed.get_mut(&joint) {
            entry.listed = walk;
        }
    };
    // (the joints taken out and the parts whose lists they left)
    let mut out = TakenOut::default();
    for (place, &node) in order.iter().enumerate() {
        moving.at = place;
        let class = state.dom.at(node).class;
        let changing: Vec<InstanceId> = if setup.kind(class) != Kind::Other {
            stamp(&mut state.joints, node);
            vec![node]
        } else if reflection.class(class).is_a(setup.base_part) && state.joints.by_part.contains_key(&node) {
            // (in no world, as in JointsService, none of its joints can be active: only its active ones are looked at, so a part
            // moved between places outside every world costs nothing for the joints that name it)
            if world_of(state, reflection, setup, node).is_none() {
                out.part(&mut state.joints, node);
                continue;
            }
            let homed: Vec<InstanceId> = state.joints.by_part[&node].homed().collect();
            let mut changing = Vec::new();
            for joint in homed {
                if state.joints.listed_parts.contains_key(&joint) || listed_now(state, reflection, setup, joint, Some(&moving)).is_some() {
                    changing.push(joint);
                }
                stamp(&mut state.joints, joint);
            }
            let mut changing = last_named_first(&state.joints, node, changing.into_iter());
            if setup.list_modes.is_some() {
                listed::return_order(state, setup, node, &mut changing, moving.returning_part == Some(node));
            }
            changing
        } else if setup.list_modes.is_some() && state.joints.by_attachment.contains_key(&node)
            && state.dom.parent_of(node).is_some_and(|parent| !setup.is_part_class(state.dom.at(parent).class)) {
            state.joints.by_attachment[&node].clone()
        } else {
            continue;
        };
        for joint in changing {
            let refreshed = refresh_attached(state, reflection, setup, joint, Some(&moving));
            if let Some(parts) = refreshed.left {
                out.joint(parts);
            }
        }
    }
    list_logged(state, reflection, setup, Some(walk));
    out.price()
}

/// `joints`, joints indexed under `part`, the last to name it first ([`Indexed::named`]).
fn last_named_first(joints: &Joints, part: InstanceId, of: impl Iterator<Item = InstanceId>) -> Vec<InstanceId> {
    let named = |joint: InstanceId| {
        joints.indexed.get(&joint).map_or(0, |entry| if entry.parts[0] == Some(part) { entry.named[0] } else { entry.named[1] })
    };
    let mut found: Vec<(u64, InstanceId)> = of.map(|joint| (named(joint), joint)).collect();
    crate::sort::by(&mut found, |a, b| b.cmp(a));
    found.into_iter().map(|(_, joint)| joint).collect()
}

/// The subtree of `id` left every world ([`reparented`]): nothing links up, and only the lists of active joints change. Down to
/// the WorldRoots and JointsServices it holds (below them every instance keeps its world and home, so no joint there changes),
/// in [`taken_up`]'s order, each active joint it carries leaves its parts' lists, and so do the active joints of each part it
/// carries, the last named first ([`Indexed::named`]; Studio 0.748: of a part's joints x1 and x3, named in that order, x3
/// leaves first, whatever the order they were parented in). A joint that is not active cannot become active by leaving, so the
/// joints that name a part and are not active are not looked at, and a subtree that leaves where no joint is active anywhere
/// costs no walk.
///
/// The work clock pays what a playing client spends on them (cost.rs JOINT_TAKEN_OUT for each joint taken out, JOINT_LIST_LEFT
/// for each part whose list it takes them out of), beyond the Parent write's own price (instance.rs).
fn left_every_world(state: &mut State, id: InstanceId) {
    // (a WorldRoot or JointsService that leaves takes its world or home along: everything below it keeps both)
    if !state.joints.scanned || state.joints.listed_parts.is_empty() || state.dom.is_home(id) {
        return;
    }
    let order = taken_up(state, id, |state, node| state.dom.is_home(node));
    let joints = &mut state.joints;
    let mut out = TakenOut::default();
    for node in order {
        if let Some(places) = joints.attached_parts.get(&node) {
            out.joint(places.map(|(part, _)| part));
            joints.detach(node);
        } else if !joints.listed_parts.contains_key(&node) {
            out.part(joints, node);
        }
        joints.detach_listed(node);
    }
    let seconds = out.price();
    if seconds > 0.0 {
        state.sched.charge(seconds);
        crate::boundary::add_cost(seconds);
    }
}

/// Model:PivotTo / ScaleTo start moving many parts: nothing settles until [`end_batch`].
pub fn begin_batch(state: &mut State) {
    state.joints.batch += 1;
}

/// The batch ends: each assembly it touched settles from its root, if the batch wrote it, else
/// from its root moved as the first of its parts the batch wrote moved. The call (whose engine Luau
/// prices itself) is charged each part carried and each joint between an assembly it wrote and
/// another (cost.rs assembly_moved).
pub fn end_batch(state: &mut State, reflection: &Reflection, hooks: &Hooks) {
    let joints = &mut state.joints;
    joints.batch = joints.batch.saturating_sub(1);
    if joints.batch > 0 {
        return;
    }
    let written = std::mem::take(&mut joints.batch_parts);
    let seeds = std::mem::take(&mut joints.batch_seeds);
    let Some(setup) = setup_of(state) else { return };
    ensure_scanned(state, reflection, &setup);
    let order: FxHashMap<InstanceId, usize> = written.iter().enumerate().map(|(index, &(part, _))| (part, index)).collect();
    let mut visited: FxHashSet<InstanceId> = FxHashSet::default();
    let (mut carried, mut between) = (0usize, 0usize);
    for seed in written.iter().map(|&(part, _)| part).chain(seeds.iter().copied()) {
        if visited.contains(&seed) || !state.joints.by_part.contains_key(&seed) || !is_part(state, reflection, &setup, seed) {
            continue;
        }
        let Some(found) = component(state, reflection, &setup, seed) else {
            visited.insert(seed);
            continue;
        };
        let tree = assemblies_of(state, reflection, &setup, &found, seed, None, true);
        for (index, assembly) in tree.list.iter().enumerate() {
            visited.extend(assembly.nodes.iter().map(|node| node.part));
            let first = assembly
                .nodes
                .iter()
                .enumerate()
                .filter_map(|(index, node)| order.get(&node.part).map(|&rank| (rank, index)))
                .min();
            if first.is_some() {
                between += tree.across[index] as usize;
            }
            if assembly.nodes.len() < 2 {
                continue;
            }
            let anchor = match first {
                Some(_) if order.contains_key(&assembly.nodes[0].part) => Anchor::Root,
                Some((rank, index)) => Anchor::Moved(index, written[rank].1),
                None => Anchor::Root,
            };
            // (nothing the batch wrote moved it: its joints changed)
            if first.is_none() {
                carried += settle(state, reflection, hooks, &setup, assembly, anchor, true);
                continue;
            }
            // (each part it wrote but the root stands where its joint held it until it is read, unless they go along: unread.rs)
            if !carries(state, assembly, anchor) {
                for node in &assembly.nodes[1..] {
                    if let Some(&rank) = order.get(&node.part) {
                        unread::note(state, node.part, written[rank].1);
                    }
                }
            }
            carried += carry(state, reflection, hooks, &setup, assembly, anchor, true);
        }
        found.settled.set(true);
        refresh_centres(state, &setup, &found);
    }
    let work = crate::cost::assembly_moved(carried, between);
    if work > 0.0 {
        state.sched.charge_priced(work);
    }
    super::broadphase::finish_touch_placement(state);
}

/// What a list of UnjoinFromOutsiders or JoinToOutsiders lists ([`listed_parts`]): its parts in the order the list first reaches
/// them, every instance looked at (the entries and those below them), and how many entries there were (each once).
#[doc(hidden)]
pub struct Listed {
    #[doc(hidden)]
    pub parts: Vec<InstanceId>,
    #[doc(hidden)]
    pub seen: FxHashSet<InstanceId>,
    #[doc(hidden)]
    pub entries: usize,
}

/// Whether MakeJoints joins by surface (`R_ENGINE_MAKE_JOINTS`, on unless `0`).
#[doc(hidden)]
pub fn make_joints_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_MAKE_JOINTS, &ON, |value| value != Some("0"))
}

/// Whether `part` and `other` are joined already for JoinToOutsiders: an active joint of the kinds the index keeps between them
/// (a rigid one or WeldConstraint that links them, one in their lists of active joints: Glue too), else, looked up once a call into
/// `held`, a Rotate, RotateP or RotateV between them, Enabled, in the Workspace or JointsService, or a Constraint (Enabled, in the
/// Workspace or JointsService) whose two attachments' parts are the two.
#[doc(hidden)]
pub fn joined(state: &mut State, reflection: &Reflection, setup: &Setup, workspace: InstanceId, part: InstanceId, other: InstanceId, held: &mut Option<FxHashSet<(InstanceId, InstanceId)>>) -> bool {
    if edges(state, reflection, setup, part).iter().any(|&(_, linked)| linked == other) {
        return true;
    }
    if let Some(list) = state.joints.attached.get(&part)
        && list.iter().any(|&joint| parts_of(state, setup, joint).contains(&Some(other)))
    {
        return true;
    }
    let pairs = held.get_or_insert_with(|| held_pairs(state, reflection, setup, workspace));
    pairs.contains(&(part.min(other), part.max(other)))
}

/// The pairs of parts (the lesser id first) a Rotate, RotateP or RotateV or a Constraint holds together ([`joined`]).
fn held_pairs(state: &mut State, reflection: &Reflection, setup: &Setup, workspace: InstanceId) -> FxHashSet<(InstanceId, InstanceId)> {
    let mut pairs = FxHashSet::default();
    let (Some(constraint), Some(attachment0), Some(attachment1)) = (reflection.class_id("Constraint"), reflection.name_id("Attachment0"), reflection.name_id("Attachment1")) else {
        return pairs;
    };
    let active = |state: &State, id: InstanceId| {
        state.dom.boolean(id, setup.enabled) != Some(false)
            && matches!(joint_home(state, id), Some(home) if home == workspace || Some(state.dom.at(home).class) == setup.joints_service)
    };
    let part_above = |state: &State, mut id: InstanceId| loop {
        id = state.dom.parent_of(id)?;
        if is_part(state, reflection, setup, id) {
            break Some(id);
        }
    };
    let mut put = |a: Option<InstanceId>, b: Option<InstanceId>| {
        if let (Some(a), Some(b)) = (a, b)
            && a != b
        {
            pairs.insert((a.min(b), a.max(b)));
        }
    };
    for name in ["Rotate", "RotateP", "RotateV"] {
        let Some(class) = reflection.class_id(name) else { continue };
        for joint in state.dom.instances_of_class(class) {
            if active(state, joint) {
                let [a, b] = parts_of(state, setup, joint);
                put(a, b);
            }
        }
    }
    let classes: Vec<ClassId> = (0..reflection.classes.len() as ClassId).filter(|&class| reflection.class(class).is_a(constraint)).collect();
    for class in classes {
        for held in state.dom.instances_of_class(class) {
            if !active(state, held) {
                continue;
            }
            let ends = [attachment0, attachment1].map(|name| reference(state, held, name).and_then(|attachment| part_above(state, attachment)));
            put(ends[0], ends[1]);
        }
    }
    pairs
}

/// A frame's rotation as rows.
#[doc(hidden)]
pub fn rows_of(frame: &Affine3A) -> [[f32; 3]; 3] {
    let m = frame.matrix3;
    [[m.x_axis.x, m.y_axis.x, m.z_axis.x], [m.x_axis.y, m.y_axis.y, m.z_axis.y], [m.x_axis.z, m.y_axis.z, m.z_axis.z]]
}

/// The classes and names a part's shape is read from ([`Shapes::body`]).
#[doc(hidden)]
pub struct Shapes {
    #[doc(hidden)]
    pub terrain: Option<ClassId>,
    #[doc(hidden)]
    pub wedge: Option<ClassId>,
    #[doc(hidden)]
    pub corner_wedge: Option<ClassId>,
    #[doc(hidden)]
    pub part: Option<ClassId>,
    #[doc(hidden)]
    pub shape: Option<NameId>,
}

impl Shapes {
    #[doc(hidden)]
    pub fn new(reflection: &Reflection) -> Self {
        Shapes {
            terrain: reflection.class_id("Terrain"),
            wedge: reflection.class_id("WedgePart"),
            corner_wedge: reflection.class_id("CornerWedgePart"),
            part: reflection.class_id("Part"),
            shape: reflection.name_id("Shape"),
        }
    }
}

/// Holds [`Joints::unpriced`] up while it lives, so it comes down however UnjoinFromOutsiders' removals end: a Parent write's error,
/// or a panic raw.rs's guard turns into one a script can catch. It holds no borrow while the removals run, and takes the state's
/// when it drops (none is held then; when one still is, the count stays), as [`BulkMoving`] does.
#[doc(hidden)]
pub struct Unpriced<'a>(#[doc(hidden)] pub &'a Engine);

impl<'a> Unpriced<'a> {
    #[doc(hidden)]
    pub fn new(engine: &'a Engine) -> Self {
        engine.state.borrow_mut().joints.unpriced += 1;
        Unpriced(engine)
    }
}

impl Drop for Unpriced<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.try_borrow_mut() {
            state.joints.unpriced = state.joints.unpriced.saturating_sub(1);
        } else {
            // (a borrow still held would leave the count raised and every later link change charged less: never so today)
            debug_assert!(std::thread::panicking(), "UnjoinFromOutsiders' unpriced count stays raised: the state is still borrowed");
        }
    }
}

/// Whether the simulation step's joints have nothing to do: no Transform changed, no legacy motor turns (scheduler.rs skip_idle)
#[doc(hidden)]
pub fn idle(state: &State) -> bool {
    state.joints.pending.is_empty() && state.joints.turning.is_empty()
}

/// The deferred Motor6D.Transform batch: each changed motor's assembly settles from its root, every part placed where its joints put
/// it (Studio 0.747, a playing client and its server: Transforms turned by 1e-6 to 1e-4 rad a frame, a Motor6D's and an
/// AnimationConstraint's, and an Animator playing the R15 idle, leave each part within 5e-7 of Part0 * C0 * Transform * C1:Inverse()
/// at PostSimulation; rigid_constraints.luau. Settled tolerantly, a slow turn left parts up to 3e-5 behind.)
pub fn step_transforms(engine: &Engine) {
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    if state.joints.pending.is_empty() {
        return;
    }
    let Some(setup) = setup_of(&state) else {
        state.joints.pending.clear();
        state.joints.clear_pending_marks();
        return;
    };
    let mut motors = std::mem::take(&mut state.joints.pending);
    state.joints.clear_pending_marks();
    ensure_scanned(&mut state, &engine.reflection, &setup);
    let mut seeds = std::mem::take(&mut state.joints.step_seeds);
    seeds.clear();
    for &motor in &motors {
        if alive(&state, motor) {
            let parts = match state.joints.indexed.get(&motor) {
                Some(entry) => entry.parts,
                None => parts_of(&state, &setup, motor),
            };
            for part in parts.into_iter().flatten() {
                if alive(&state, part) {
                    seeds.push(part);
                }
            }
        }
    }
    settle_roots(&mut state, &engine.reflection, &hooks, &setup, &seeds, false);
    seeds.clear();
    if seeds.capacity() <= 4096 && state.joints.step_seeds.is_empty() {
        state.joints.step_seeds = seeds;
    }
    motors.clear();
    if motors.capacity() <= 4096 && state.joints.pending.is_empty() {
        state.joints.pending = motors;
    }
}

/// The simulation step's legacy motors, at the end of a frame of `delta` seconds that ends at `now`: each active Motor (and Motor6D)
/// whose CurrentAngle is not its DesiredAngle turns toward it by its MaxVelocity a 60th of a second, for as many 240ths as the frame
/// holds, and lands on DesiredAngle itself where no more than that is left (a NaN DesiredAngle turns it down), and its assembly settles
/// from its root. Studio 0.751, a playing client and its server, three sessions each: all 686 angles of 11 motors on their way, to the
/// bit. How many 240ths a client's frame holds goes by real time, so its angle after a frame varies between runs. The angle changes
/// without Changed events, as physics moves parts. A motor outside every world does not turn. Its assembly's parts are placed where the
/// joints put them, as [`step_transforms`] places them (a client's: a motor turning 1e-5 rad a frame leaves its part within 4e-7).
pub fn step_motors(engine: &Engine, now: f64, delta: f64) {
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    if state.joints.turning.is_empty() {
        return;
    }
    // (a frame's time summed from its steps may fall a rounding short of the step it ends on)
    let ticks = |time: f64| (time * 240.0 + 1e-6).floor();
    let frames = (ticks(now) - ticks(now - delta)) as f32 * (1.0 / 240.0) * 60.0;
    if frames <= 0.0 {
        return;
    }
    let Some(setup) = setup_of(&state) else { return };
    let (Some(current_name), Some(desired_name), Some(velocity_name)) = (setup.current_angle, setup.desired_angle, setup.max_velocity) else { return };
    let mut motors: Vec<InstanceId> = state.joints.turning.iter().copied().collect();
    motors.sort_by_key(|&motor| state.dom.get(motor).map(|instance| instance.serial));
    ensure_scanned(&mut state, &engine.reflection, &setup);
    let mut seeds = Vec::new();
    for motor in motors {
        if !alive(&state, motor) {
            state.joints.turning.remove(&motor);
            continue;
        }
        if listed_now(&state, &engine.reflection, &setup, motor, None).is_none() {
            continue;
        }
        let read = |name: NameId| state.dom.number(motor, name).unwrap_or(0.0) as f32;
        let (angle, desired, turn) = (read(current_name), read(desired_name), read(velocity_name).abs() * frames);
        let left = desired - angle;
        if left == 0.0 || turn == 0.0 {
            state.joints.turning.remove(&motor);
            continue;
        }
        let angle = if turn >= left.abs() { desired } else { angle + if left > 0.0 { turn } else { -turn } };
        core::raw_set_unsignalled(&mut state, &engine.reflection, &hooks, motor, current_name, Value::Number(f64::from(angle)));
        seeds.extend(parts_of(&state, &setup, motor).into_iter().flatten());
    }
    if !seeds.is_empty() {
        settle_roots(&mut state, &engine.reflection, &hooks, &setup, &seeds, false);
    }
}
