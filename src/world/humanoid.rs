//! Humanoid health, death, script-requested states and MoveTo's clock. Measured in
//! Roblox 0.747.0.7471481 playing client and server, script identity 2 (tools/parity/probes/humanoid_damage.luau,
//! humanoid_death.luau, humanoid_states.luau, humanoid_root.luau, humanoid_move_to.luau and loopback/humanoid_replication.luau,
//! each captured twice; a client and a server alike unless said):
//!
//! - **Root.** RootPart is the BasePart named "HumanoidRootPart" directly under the Humanoid's parent (a Model, a Folder, an Actor,
//!   a part), else the one named "Torso" (RigType R6) or "UpperTorso" (R15); the model's PrimaryPart plays no part. Without a root
//!   nothing here runs: the state reads Running in the Workspace, no request is taken and nothing dies.
//! - **Health.** A script's write is held to 0..MaxHealth (NaN stays); MaxHealth's to 0 and up (NaN is 0) and changes no Health.
//!   Each change fires Changed, the property's signal and HealthChanged(the value then); a MaxHealth change fires HealthChanged
//!   with the Health it has. TakeDamage takes its amount off in float32, held to nothing: it goes below 0, and a negative amount
//!   above MaxHealth. It does nothing while a ForceField is a child of the root part or of an ancestor of it below the Workspace
//!   (its model; the Visible switch plays no part): one in the model of a Humanoid with no root protects nothing.
//! - **The step** runs once a frame, after PreAnimation's handlers and before Stepped's: GetState reads the new state at Stepped,
//!   and the events' handlers run at the flush in between. A Humanoid under the Workspace's own world (not a WorldModel's) is
//!   stepped; everywhere else the state is None, and coming back starts it over as Running.
//! - **Who moves it** ([`Kept::owned`]). A root in an assembly with no anchored part is this side's to move from then on, anchored
//!   later or not. One anchored since it came (and, on a loopback run's client, every Humanoid its server made) is nobody's: it goes
//!   from Running to FallingDown at its first step unless that state is switched off, and takes no request. A client's copy of a
//!   server's follows the server's state.
//! - **Death.** Health at or below 0 at the step (a Health that came back by then kills nothing), with a Humanoid that was seen alive
//!   (a Health write above 0, or a step above 0: one that was at 0 from the start lives on), and the Dead state switched on; or the
//!   neck gone, the joint of any kind between the "Head" and the torso the root rules name, while RequiresNeck is on. A server kills
//!   every Humanoid it steps, and sets Health 0; a client only those it moves, and leaves their Health. In order: Sit and
//!   PlatformStand go off as the state is left, a Humanoid this side moves, whose Health was above 0 at the step before, has its
//!   model's joints broken (BreakJointsOnDeath, as Model:BreakJoints breaks them), Health is set to 0, then the left state's event,
//!   Died and StateChanged. A server sets the Health of a dead one back to 0 at every step. Died fires again as Dead is left
//!   (ChangeState after a death does that).
//! - **States.** ChangeState takes an item, a number cut toward zero or a name (an unknown name is None) and returns at once; the
//!   last request of a frame is taken at the step, before death is looked at, whatever SetStateEnabled says (ChangeState(Dead) kills
//!   with Dead switched off), but by a Humanoid this side does not move. RunningNoPhysics and StrafingNoPhysics are Running; None and
//!   the state it is in change nothing. SetStateEnabled fires StateEnabledChanged at every call (None is always on); a clone starts
//!   with every state on. Sit and PlatformStand move it to Seated and PlatformStanding and back to Running.
//!   EvaluateStateMachine off stops all of it: GetState reads FallingDown, and ChangeState changes that at once, events and all. A
//!   clone does not copy Sit, PlatformStand, Jump, MoveDirection, WalkToPoint, WalkToPart, CameraOffset and TargetPoint.
//! - **MoveTo** sets WalkToPart (a BasePart, or nil) and WalkToPoint (in the part's space when there is one), WalkToPoint's Changed
//!   firing even when it is the same, and starts an 8 second clock that counts only while there is a root to step. At a step
//!   MoveToFinished fires true with the root within 1 stud of the point across the ground (under it, the height left out), or within
//!   a sixteenth of the root's speed when that is more ([`walk_reach`]), with the part gone from the Workspace, or with the root lost, and false when the clock has run out; it fires false at once when a script
//!   moves the root (a CFrame changed, to the point itself too). Writing WalkToPoint starts a walk too, WalkToPart does not, Move in
//!   some direction ends one without an event; death, anchoring and EvaluateStateMachine change nothing about it.
//! - **Move** sets MoveDirection in the call (and its Changed) for a Humanoid in the DataModel; outside it the call changes nothing.
//!   The direction with a NaN or an infinite component is none; otherwise each component is held to ±1e6 and the result is its unit
//!   in float32 (each component times 1 / sqrt of the squared length), none when the squared length is 1e-5 or less. Relative to the
//!   camera, the Workspace's CurrentCamera's look flattened to the ground and made a unit is forward and (-forward.z, 0, forward.x)
//!   right: the direction's x goes right and its -z forward, its y is dropped (a camera that looks straight up or down leaves none).
//!   MoveDirection stays until the next Move, MoveTo or WalkToPoint write, which set it to none after WalkToPoint's Changed (a
//!   write of the point it holds too, with no WalkToPoint Changed: Studio 0.751, client and server); death, Sit, EvaluateStateMachine and leaving the Workspace leave it, and
//!   a clone starts without it.
//!   (tools/parity/probes/humanoid_move.luau; the unit's last bit differs in about 1 direction of 25, and a camera's turn by up to
//!   1e-6 near a vertical look: docs/engine.md.)
//! - **Jump** is kept as written until the step takes it: every move to another state at the step sets it false first (after Sit and
//!   PlatformStand go off, before a death's joints and the events), the first step's too. A Humanoid this side moves jumps at its
//!   step when Jump is set, its root's assembly holds no anchored part now, it stands (Running, Seated or PlatformStanding), Jumping
//!   is switched on and it has something to jump with (JumpPower with UseJumpPower, else JumpHeight, above 0): after a request and a
//!   death, before Sit and PlatformStand and the first step's start. Coming into the Workspace sets Jump false.
//!   (tools/parity/probes/humanoid_jump.luau)
//! - **AutoJumpEnabled** makes the local player's own character jump over what it walks into, as Jump does, while the player uses touch
//!   controls (UserInputService.PreferredInput is Touch), as its reference page says: physics/humanoid/auto_jump.rs. Physics only.
//! - **Torso, LeftLeg and RightLeg** (deprecated) read the RootPart and the BasePart named "Left Leg" and "Right Leg" (R15:
//!   "LeftUpperLeg" and "RightUpperLeg") directly under the Humanoid's parent, wherever it is; a write is cast and changes nothing,
//!   no Changed. (tools/parity/probes/humanoid_limbs.luau)
//! - **TargetPoint** keeps a script's write and its changed signal does not fire for it (an unmodified Studio 0.751 play test's client, two
//!   sessions alike, recording parity/observable_members/2026-12-19-104514-04c19f, where AutomaticScalingEnabled's fired once;
//!   Changed itself, not recorded, follows the signal).
//!
//! During physics-enabled play, the motor in [`super::physics::humanoid`] consumes accepted input
//! and returns floor, ladder and motion observations for the next state transition. With physics
//! disabled, freely moving characters keep the state set here, and methods requiring simulation
//! report the original missing behavior.

use std::rc::Rc;

use glam::{Affine3A, Vec3};
use mlua::prelude::*;
use rustc_hash::FxHashMap;

use super::{camera, frame, joints, parts, physics::humanoid::{WalkInput, ragdoll}};
use crate::{
    ClassId, Engine, InstanceId, K, NameId, Reflection, State, instance as core,
    lua::{Args, Flow, Ret, convert, enum_item_value, instance_value, none, raise, values}, scheduler::Muted,
    services::{getter, method}, value::Value,
};

#[doc(hidden)]
pub use r_engine_kinds::world::humanoid::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::humanoid::in_engine;
#[doc(hidden)]
pub use r_engine_services::world::humanoid::in_services;
pub(crate) use in_kinds::{CLIMBING, JUMPING, RUNNING};
use in_kinds::{Corpse, Walk};
pub(crate) use in_engine::SWIMMING;
pub use in_engine::{Humanoids, Names, unsaved};
pub(crate) use in_services::{
    DEAD, FALLING_DOWN, FLYING, FREEFALL, GETTING_UP, LANDED, PHYSICS, PLATFORM_STANDING, RAGDOLL, SEATED,
    state_now,
};
use in_services::{NONE, in_workspace, read_state};
use crate::world::humanoid::in_services::NamesInServices as _;
use crate::world::physics::humanoid::auto_jump::in_motion::ControllersInMotion as _;
use crate::world::physics::humanoid::in_motion::ControllersInMotion as _;
use crate::world::physics::humanoid::in_services::FeedbackInServices as _;
const RUNNING_NO_PHYSICS: u8 = 10;
const STRAFING_NO_PHYSICS: u8 = 11;

/// How long a MoveTo walks before MoveToFinished(false)
const WALK_SECONDS: f64 = 8.0;

/// How near its point ends a MoveTo: what the root covers in a sixteenth of a second at the speed it has, whichever way it moves, and
/// at least a stud. WalkSpeed has no part in it: an anchored root's walk at WalkSpeed 250 ends within a stud, one thrown up, back or
/// aside at 64 within 4 (tools/parity/probes/humanoid_walk_reach.luau).
fn walk_reach(state: &State, names: &Names, root: InstanceId) -> f32 {
    let speed = state.dom.raw_get(root, names.velocity).and_then(frame::vector_of).unwrap_or_default().length();
    (speed / 16.0).max(1.0)
}

/// Move's hold on each component of a direction, and the squared length at or below which it is none (measured: 0.003162 is,
/// 0.0031623 is not)
const MOVE_LIMIT: f32 = 1e6;
const MOVE_DEAD: f32 = 1e-5;

/// The properties a place does not save, which a clone starts without (measured; Health is saved as Health_XML and copied)
const UNSAVED: [&str; 8] = ["WalkToPoint", "WalkToPart", "PlatformStand", "Sit", "Jump", "MoveDirection", "CameraOffset", "TargetPoint"];

/// The states physics moves a character on from (module documentation): asking for one reports itself.
const PHYSICAL: [u8; 8] = [FALLING_DOWN, RAGDOLL, JUMPING, SWIMMING, FREEFALL, FLYING, LANDED, CLIMBING];

/// A BasePart of that name directly under `holder`.
fn part_named(state: &State, reflection: &Reflection, names: &Names, holder: InstanceId, name: &[u8]) -> Option<InstanceId> {
    state.dom.children_of(holder).iter().copied().find(|&child| {
        let child = state.dom.at(child);
        child.name.as_bytes() == name && reflection.class(child.class).is_a(names.base_part)
    })
}

/// The part a Humanoid takes for its limb `name` in the model `holder`: the one that came into the model last, until a part takes the
/// name by a rename, which makes it the first child of that name again (Studio 0.747, a server and a client:
/// measure-humanoid/limb-choice, and dead-head-conditions two-heads).
fn limb(state: &State, reflection: &Reflection, names: &Names, holder: InstanceId, name: &[u8]) -> Option<InstanceId> {
    let newest = state.humanoids.newest.iter().find(|&&(of, part)| {
        of == holder && state.dom.get(part).is_some_and(|part| part.parent == Some(holder) && part.name.as_bytes() == name)
    });
    newest.map(|&(_, part)| part).or_else(|| part_named(state, reflection, names, holder, name))
}

/// The part `part` left `old` or came into `new` (physics/humanoid/mod.rs): beside an earlier part of its limb's name it is the limb.
pub(super) fn limb_moved(engine: &Engine, state: &mut State, part: InstanceId, old: Option<InstanceId>, new: Option<InstanceId>) {
    let reflection = &engine.reflection;
    for holder in [old, new].into_iter().flatten() {
        look_again(state, holder);
    }
    if !state.humanoids.newest.is_empty() {
        state.humanoids.newest.retain(|&(_, other)| other != part);
    }
    let Some(names) = state.humanoids.names.clone() else { return };
    let Some(holder) = new.filter(|&holder| state.dom.get(holder).is_some()) else { return };
    let Some(humanoid) = state.dom.find_child_of_class(holder, names.humanoid) else { return };
    let name = state.dom.at(part).name.clone();
    if !ragdoll::is_limb(name.as_bytes()) {
        return;
    }
    if state.dom.boolean(humanoid, names.evaluate) != Some(false) && let Some(mask) = limb_flags(engine, state, &names, humanoid) {
        ragdoll::flag_limb(engine, state, part, is_r15(state, &names, humanoid), mask);
    }
    newest_limb(state, reflection, &names, holder, part);
}

/// Makes `part` the limb of its name in `holder`: listed only beside another of that name, so the list holds the doubled limbs alone.
fn newest_limb(state: &mut State, reflection: &Reflection, names: &Names, holder: InstanceId, part: InstanceId) {
    let name = state.dom.at(part).name.clone();
    if part_named(state, reflection, names, holder, name.as_bytes()) == Some(part) && !doubled(state, holder, name.as_bytes()) {
        return;
    }
    let State { humanoids, dom, .. } = state;
    humanoids.newest.retain(|&(of, other)| {
        other != part && dom.get(other).is_some_and(|other| other.parent == Some(of) && (of != holder || other.name != name))
    });
    humanoids.newest.push((holder, part));
}

/// The parts listed as the limb beside an earlier one of their name.
#[doc(hidden)]
pub fn doubled_limbs(state: &State) -> Vec<InstanceId> {
    state.humanoids.newest.iter().map(|&(_, part)| part).collect()
}

/// Whether a later part of the limb name `name` is listed for `holder` ([`Humanoids::newest`]).
fn doubled(state: &State, holder: InstanceId, name: &[u8]) -> bool {
    state.humanoids.newest.iter().any(|&(of, part)| {
        of == holder && state.dom.get(part).is_some_and(|part| part.parent == Some(holder) && part.name.as_bytes() == name)
    })
}

/// The collision flags a Humanoid in the Workspace gives its limbs where they stand, by its state. None: it gives none (outside, or
/// another side's).
fn limb_flags(engine: &Engine, state: &State, names: &Names, id: InstanceId) -> Option<ragdoll::Mask> {
    if !in_workspace(state, &engine.reflection, names, id) || crate::loopback::is_copy(engine, id) {
        return None;
    }
    let now = state.humanoids.kept.get(&id).map_or(RUNNING, |kept| kept.state);
    Some(ragdoll::Mask::of(now))
}

fn is_r15(state: &State, names: &Names, id: InstanceId) -> bool {
    let rig = state.dom.raw_get(id, names.rig_type).and_then(Value::as_enum);
    rig.is_some() && rig == names.r15
}

/// The Humanoids that came into the Workspace give their limbs the flags of their state, evaluated or not, unsignalled and inside the
/// write that brought them. One that came with its model takes every part of a limb's name in turn, so the last is the limb; one that
/// came into a model there takes the first (Studio 0.747: measure-humanoid/limb-entry, limb-choice limb-outside-world).
pub(super) fn take_limbs(engine: &Engine, state: &mut State) {
    if state.humanoids.arrived.is_empty() {
        return;
    }
    let Some(names) = state.humanoids.names.clone() else { return };
    for (id, with_model) in std::mem::take(&mut state.humanoids.arrived) {
        let Some(holder) = state.dom.get(id).and_then(|humanoid| humanoid.parent) else { continue };
        let Some(mask) = limb_flags(engine, state, &names, id) else { continue };
        let r15 = is_r15(state, &names, id);
        if !with_model {
            for &name in ragdoll::limbs(r15) {
                if let Some(part) = part_named(state, &engine.reflection, &names, holder, name) {
                    ragdoll::flag_limb(engine, state, part, r15, mask);
                }
            }
            continue;
        }
        let parts: Vec<InstanceId> = state.dom.children_of(holder).iter().copied().filter(|&child| {
            let child = state.dom.at(child);
            ragdoll::is_limb(child.name.as_bytes()) && engine.reflection.class(child.class).is_a(names.base_part)
        }).collect();
        for part in parts {
            ragdoll::flag_limb(engine, state, part, r15, mask);
            newest_limb(state, &engine.reflection, &names, holder, part);
        }
    }
}

/// [`limb`] of Humanoid `id`.
pub(super) fn limb_of(state: &State, reflection: &Reflection, id: InstanceId, name: &[u8]) -> Option<InstanceId> {
    limb(state, reflection, state.humanoids.names.as_ref()?, state.dom.get(id)?.parent?, name)
}

/// The part `part` took another name: the first child of that name is the limb.
pub(super) fn limb_renamed(state: &mut State, part: InstanceId) {
    let Some(holder) = state.dom.get(part).and_then(|instance| instance.parent) else { return };
    look_again(state, holder);
    if state.humanoids.newest.is_empty() {
        return;
    }
    let State { humanoids, dom, .. } = state;
    let name = dom.at(part).name.as_bytes();
    humanoids.newest.retain(|&(of, other)| of != holder || other != part && dom.get(other).is_some_and(|other| other.name.as_bytes() != name));
}

/// The model `holder` got a Humanoid or lost it: its limbs are the first children of their names.
pub(super) fn limbs_reset(state: &mut State, holder: InstanceId) {
    state.humanoids.newest.retain(|&(of, _)| of != holder);
    look_again(state, holder);
}

fn look_again(state: &mut State, holder: InstanceId) {
    for corpse in &mut state.humanoids.corpses {
        corpse.stale |= corpse.holder == Some(holder);
    }
}

fn torso_name(state: &State, names: &Names, id: InstanceId) -> &'static [u8] {
    let rig = state.dom.raw_get(id, names.rig_type).and_then(Value::as_enum);
    if rig.is_some() && rig == names.r15 { b"UpperTorso" } else { b"Torso" }
}

/// Whether the Humanoid's torso is in Terrain water.
fn in_water(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> bool {
    !state.terrain.is_empty() && state.dom.at(id).parent
        .and_then(|holder| part_named(state, reflection, names, holder, torso_name(state, names, id)))
        .is_some_and(|torso| super::physics::humanoid::swim::in_water(state, names.cframe, torso))
}

/// Humanoid.RootPart (module documentation).
fn root_of(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> Option<InstanceId> {
    let holder = state.dom.get(id)?.parent?;
    part_named(state, reflection, names, holder, b"HumanoidRootPart").or_else(|| part_named(state, reflection, names, holder, torso_name(state, names, id)))
}

/// [`root_of`] at a step: the "HumanoidRootPart" last found while it still is one.
fn stepped_root(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) -> Option<InstanceId> {
    let holder = state.dom.at(id).parent;
    let last = state.humanoids.kept.get(&id).and_then(|kept| kept.root);
    let still = |root: InstanceId| state.dom.get(root).is_some_and(|part| part.parent == holder && part.name.as_bytes() == b"HumanoidRootPart");
    if let Some(last) = last.filter(|&root| still(root)) {
        return Some(last);
    }
    let root = root_of(state, reflection, names, id);
    if let Some(kept) = state.humanoids.kept.get_mut(&id) {
        kept.root = root;
    }
    root
}

/// Whether the Humanoid's neck is there: a joint between its "Head" and its torso (the one last found, while it still is): any entry
/// of the torso's one list ([`joints::part_joints`]), a constraint or a Rotate joint as well as a rigid joint, but not a
/// NoCollisionConstraint (Studio 0.747, a playing client and its server: tools/parity/probes/humanoid_neck_kinds.luau).
fn neck(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) -> bool {
    let Some(holder) = state.dom.at(id).parent else { return false };
    let torso = torso_name(state, names, id);
    // (a torso or a head that came beside the first is the limb, and has a neck of its own or none: limb-choice second-Torso-*,
    // second-Head-*, r6-* and r15-*)
    let again = doubled(state, holder, torso) || doubled(state, holder, b"Head");
    if !again && let Some([torso_part, head, joint]) = state.humanoids.kept.get(&id).and_then(|kept| kept.joint) {
        let named = |part: InstanceId, name: &[u8]| state.dom.get(part).is_some_and(|part| part.parent == Some(holder) && part.name.as_bytes() == name);
        if named(torso_part, torso) && named(head, b"Head") && state.dom.get(joint).is_some() {
            let pair = joints::listed_pair(state, reflection, joint);
            if pair == Some([torso_part, head]) || pair == Some([head, torso_part]) {
                return true;
            }
        }
    }
    let found = limb(state, reflection, names, holder, torso).zip(limb(state, reflection, names, holder, b"Head")).and_then(|(torso, head)| {
        joints::part_joints(state, reflection, torso).iter().find(|entry| entry.other == head).map(|entry| [torso, head, entry.joint])
    });
    if let Some(kept) = state.humanoids.kept.get_mut(&id) {
        kept.joint = found;
    }
    found.is_some()
}

/// Whether the part's assembly holds no anchored part.
fn free(state: &mut State, reflection: &Reflection, names: &Names, part: InstanceId) -> bool {
    if state.dom.boolean(part, names.anchored) != Some(false) {
        return false;
    }
    joints::root_part(state, reflection, part).is_some_and(|root| state.dom.boolean(root, names.anchored) == Some(false))
}

/// Whether a ForceField protects the Humanoid from TakeDamage (module documentation).
fn protected(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> bool {
    let Some(field) = names.force_field else { return false };
    field_protects(state, reflection, names.workspace, field, root_of(state, reflection, names, id))
}

pub(super) fn field_protects(state: &State, reflection: &Reflection, workspace: ClassId, field: ClassId, mut at: Option<InstanceId>) -> bool {
    while let Some(holder) = at {
        let instance = state.dom.at(holder);
        if reflection.class(instance.class).is_a(workspace) {
            return false;
        }
        if state.dom.find_child_of_class(holder, field).is_some() {
            return true;
        }
        at = instance.parent;
    }
    false
}

/// A value a script writes to a Humanoid's Health or MaxHealth, as a client stores it: Health held to 0..MaxHealth (NaN as it is),
/// MaxHealth to 0 and up (NaN is 0). Any other value as it is.
pub fn as_stored(engine: &Engine, id: InstanceId, name: NameId, value: Value) -> Value {
    if name != K::Health as NameId && name != K::MaxHealth as NameId {
        return value;
    }
    let Value::Number(number) = value else { return value };
    let state = engine.state.borrow();
    if !state.humanoids.names.as_ref().is_some_and(|names| engine.reflection.class(state.dom.at(id).class).is_a(names.humanoid)) {
        return value;
    }
    if name == K::MaxHealth as NameId {
        return Value::Number(if number >= 0.0 { number } else { 0.0 });
    }
    let max = state.dom.number(id, K::MaxHealth as NameId).unwrap_or(100.0);
    let held = if number > max { max } else { number };
    Value::Number(if held < 0.0 { 0.0 } else { held })
}

/// A node of a tree that came into the Workspace from outside it (gravity.rs, which walks it): a Humanoid starts over, stepped from
/// the next step on, its Jump false.
#[inline]
pub(super) fn entered(state: &mut State, reflection: &Reflection, node: InstanceId, with_model: bool) {
    if Some(state.dom.at(node).class) != state.humanoids.class {
        return;
    }
    let jump = state.humanoids.names.as_ref().map(|names| names.jump);
    if let Some(jump) = jump
        && let Some(kept) = state.humanoids.kept.get_mut(&node).filter(|kept| kept.jump)
    {
        kept.jump = false;
        state.dom.exchange(node, jump, Value::Bool(false));
        core::fire_computed_changed(state, reflection, node, jump);
    }
    start_over(state, node, with_model);
}

/// The end of a physics frame: Jump goes back to false on each swimmer it pushed.
pub(super) fn swimmers_pushed(state: &mut State, reflection: &Reflection) {
    let Some(control) = state.humanoids.control.clone() else { return };
    let pushed = control.borrow_mut().pushed();
    let Some(jump) = state.humanoids.names.as_ref().map(|names| names.jump).filter(|_| !pushed.is_empty()) else { return };
    for id in pushed {
        if let Some(kept) = state.humanoids.kept.get_mut(&id) { kept.jump = false; }
        state.dom.exchange(id, jump, Value::Bool(false));
        core::fire_computed_changed(state, reflection, id, jump);
    }
}

/// A Humanoid in the Workspace starts over, stepped from the next step on.
fn start_over(state: &mut State, node: InstanceId, with_model: bool) {
    let humanoids = &mut state.humanoids;
    let kept = humanoids.kept.entry(node).or_default();
    (kept.state, kept.fresh, kept.owned, kept.healthy, kept.asked) = (RUNNING, true, false, [false; 2], None);
    kept.floor_sampled = false;
    (kept.neck, kept.necked) = (false, false);
    if !kept.placed {
        kept.placed = true;
        humanoids.placed.push(node);
    }
    humanoids.corpses.retain(|corpse| corpse.id != node);
    humanoids.arrived.push((node, with_model));
    if let Some(holder) = state.dom.at(node).parent {
        limbs_reset(state, holder);
    }
}

/// Lists a Humanoid in the Workspace that came without a walk of its tree (a level of a lazily made plan) when something is asked of it.
fn listed(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) {
    if !state.humanoids.kept.get(&id).is_some_and(|kept| kept.placed) && in_workspace(state, reflection, names, id) {
        start_over(state, id, true);
    }
}

fn fire(state: &mut State, id: InstanceId, event: NameId, args: Vec<Value>) {
    core::fire_event(state, id, event, args);
}

/// The event of a state left (`on` false) or entered: a speed for Running (0: nothing moves here), the switch for the others, none
/// for Swimming and Climbing at rest.
fn state_event(state: &mut State, names: &Names, id: InstanceId, of: u8, on: bool) {
    if matches!(of, RUNNING | CLIMBING) && super::physics::humanoid::speed_event(state, id, super::physics::humanoid::SpeedReport::State(of)) { return; }
    let Some(event) = names.events[of as usize] else { return };
    let args = match of {
        SWIMMING => return,
        RUNNING => vec![Value::Number(0.0)],
        DEAD => Vec::new(),
        SEATED => vec![Value::Bool(on), if on { super::physics::humanoid::seat::part(state, id).map_or(Value::Nil, Value::Instance) } else { Value::Nil }],
        _ => vec![Value::Bool(on)],
    };
    fire(state, id, event, args);
}

/// The events of a move from one state to another: the left one's, the entered one's, StateChanged.
fn state_events(state: &mut State, names: &Names, id: InstanceId, from: u8, to: u8) {
    // speed-boundaries: the newly active ground drive reports horizontal motion
    // before outgoing and incoming state events. At rest it emits no speed here.
    if state.humanoids.control.is_some() && matches!(to, RUNNING | LANDED | CLIMBING) {
        super::physics::humanoid::speed_event(state, id, super::physics::humanoid::SpeedReport::EnterDrive);
    }
    if to == SWIMMING && let Some(event) = names.events[SWIMMING as usize] {
        fire(state, id, event, vec![Value::Number(0.0)]);
    }
    state_event(state, names, id, from, false);
    state_event(state, names, id, to, true);
    fire(state, id, names.state_changed, vec![names.item(from), names.item(to)]);
    // (a client's character sounds follow it: world/character_sounds.rs)
    super::character_sounds::moved(state, id, to);
}

/// What one Humanoid's step has to do, as its properties stand.
struct Frame {
    root: Option<InstanceId>,
    physical: Option<super::physics::humanoid::Feedback>,
    /// The Humanoid follows the state replicated by its current simulation owner.
    remote: bool,
    server: bool,
    /// It walks into something AutoJumpEnabled makes it jump over ([`auto_jumps`])
    obstacle: bool,
}

/// Whether the Humanoids' step without physics has nothing to do: the Workspace's were listed and none is in it (scheduler.rs
/// skip_idle)
pub(crate) fn idle(state: &State) -> bool {
    let humanoids = &state.humanoids;
    humanoids.names.is_none() || (humanoids.scanned && humanoids.placed.is_empty())
}

/// The Humanoids' step (services/mod.rs: after PreAnimation's handlers, before Stepped's), in the order they came into the Workspace
/// (a client's own order changes from session to session).
pub(crate) fn step(lua: &Lua, engine: &Rc<Engine>, delta: f64) -> LuaResult<()> {
    if engine.options.physics {
        super::ownership::update(engine);
        super::physics::humanoid::scale::apply(lua, engine)?;
        if engine.options.server() { super::physics::humanoid::seat::advance(engine); }
    }
    let (names, mut placed) = {
        let mut state = engine.state.borrow_mut();
        let Some(names) = state.humanoids.names.clone() else { return Ok(()) };
        if !state.humanoids.scanned {
            state.humanoids.scanned = true;
            let workspace = engine.world().workspace;
            for node in state.dom.descendants(workspace) {
                let known = state.humanoids.kept.get(&node).is_some_and(|kept| kept.placed);
                if !known && state.dom.at(node).class == names.humanoid && in_workspace(&state, &engine.reflection, &names, node) {
                    start_over(&mut state, node, true);
                }
            }
        }
        if engine.options.physics { take_limbs(engine, &mut state) } else { state.humanoids.arrived.clear() }
        if state.humanoids.placed.is_empty() {
            return Ok(());
        }
        (names, std::mem::take(&mut state.humanoids.placed))
    };
    let muted = Muted::raise(&engine.state.borrow().sched.muted);
    placed.retain(|&id| step_one(engine, &names, id, delta));
    corpses(engine, &names);
    drop(muted);
    let mut state = engine.state.borrow_mut();
    // (nothing above runs a script: what came meanwhile is none of them)
    placed.append(&mut state.humanoids.placed);
    state.humanoids.placed = placed;
    Ok(())
}

/// Each step, a Humanoid that died in the Workspace breaks its model's joints again, those made since, and gives its head CanCollide
/// back, with its Changed, while BreakJointsOnDeath, RequiresNeck and EvaluateStateMachine are on: the head joined or not, written or
/// not, and from the step it dies in. One that came into the Workspace dead does neither, nor one that had no neck to lose when it
/// died (Studio 0.747: measure-humanoid/dead-head-collision, -triggers, -conditions and -edges, limb-entry neck-*).
fn corpses(engine: &Rc<Engine>, names: &Names) {
    if engine.state.borrow().humanoids.corpses.is_empty() {
        return;
    }
    let mut corpses = std::mem::take(&mut engine.state.borrow_mut().humanoids.corpses);
    corpses.retain_mut(|corpse| corpse_step(engine, names, corpse));
    let mut state = engine.state.borrow_mut();
    corpses.append(&mut state.humanoids.corpses);
    state.humanoids.corpses = corpses;
}

/// One corpse's step; whether it still is one.
fn corpse_step(engine: &Rc<Engine>, names: &Names, corpse: &mut Corpse) -> bool {
    let reflection = &engine.reflection;
    let (model, breaks) = {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        if state.dom.get(corpse.id).is_none() || !state.humanoids.kept.get(&corpse.id).is_some_and(|kept| kept.placed && kept.state == DEAD) {
            return false;
        }
        if [names.evaluate, names.break_joints, names.requires_neck].into_iter().any(|switch| state.dom.boolean(corpse.id, switch) == Some(false)) {
            return true;
        }
        let model = rig_of(state, reflection, names, corpse.id);
        let listed = joints::listings(state, reflection);
        (model, (corpse.stale || corpse.holder != model || corpse.joints != listed) && decides_corpse(engine, state, names, corpse.id))
    };
    if breaks && let Some(model) = model {
        parts::break_model_joints(engine, model);
    }
    let mut state = engine.state.borrow_mut();
    let state = &mut *state;
    if breaks {
        corpse.joints = joints::listings(state, reflection);
    }
    let holder = rig_of(state, reflection, names, corpse.id);
    if corpse.stale || corpse.holder != holder {
        (corpse.holder, corpse.stale) = (holder, false);
        corpse.head = holder.and_then(|holder| limb(state, reflection, names, holder, b"Head"));
    }
    if let Some(head) = corpse.head
        && state.dom.boolean(head, names.can_collide) == Some(false)
        && decides_corpse(engine, state, names, corpse.id)
    {
        core::raw_set(state, reflection, &engine.hooks.borrow(), head, names.can_collide, Value::Bool(true));
    }
    true
}

/// The model whose joints and head a corpse looks after: its parent while a root is there, never the Workspace itself (a dead Humanoid
/// right under it left a loose Head there and the rigs beside it alone: dead-head-conditions break-head-away and the keep rigs, beside
/// break-humanoid-away).
fn rig_of(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> Option<InstanceId> {
    let holder = state.dom.get(id)?.parent?;
    let world = reflection.class(state.dom.at(holder).class).is_a(names.world_root);
    (!world && root_of(state, reflection, names, id).is_some()).then_some(holder)
}

/// Whether this side looks after the corpse of Humanoid `id`: the side that simulates it, and for a player's character its server and
/// that player's client, whoever simulates it (a play session's server and client, 0.747:
/// tools/parity/probes/loopback/dead_head_replication.luau).
fn decides_corpse(engine: &Engine, state: &mut State, names: &Names, id: InstanceId) -> bool {
    let copied = crate::loopback::is_copy(engine, id);
    if engine.loopback.borrow().is_none() {
        return !copied;
    }
    let character = state.dom.at(id).parent.and_then(|holder| crate::services::players::of_character(state, holder));
    if character.is_some_and(|player| engine.options.server() || Some(player) == engine.world().local_player) {
        return true;
    }
    match root_of(state, &engine.reflection, names, id) {
        Some(root) => {
            let body = super::joints::grid_root(state, &engine.reflection, root);
            !super::ownership::remote(engine, state, body)
        }
        None => !copied,
    }
}

/// One Humanoid's step; whether it is still in the Workspace.
fn step_one(engine: &Rc<Engine>, names: &Names, id: InstanceId, delta: f64) -> bool {
    let reflection = &engine.reflection;
    let copied = crate::loopback::is_copy(engine, id);
    let (frame, chair) = {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        if state.dom.get(id).is_none() || !in_workspace(state, reflection, names, id) {
            release_controller(state, id);
            if let Some(kept) = state.humanoids.kept.get_mut(&id) {
                kept.placed = false;
            }
            return false;
        }
        let root = stepped_root(state, reflection, names, id);
        let physical = state.humanoids.control.clone().and_then(|control| {
            let water = in_water(state, reflection, names, id);
            let mut controls = control.borrow_mut();
            let i = controls.index(id)?;
            let rig = &mut controls.rigs[i];
            rig.feedback.age += delta as f32;
            // Studio charges the landing callback too. With 5, 3, 4
            // fine ticks it returns on the third callback. At one tick
            // the rounded countdown keeps Landed for twelve callbacks.
            if rig.drive.state != LANDED { rig.feedback.landing = 0.05; }
            rig.feedback.landing -= delta as f32;
            rig.feedback.water = water;
            let mut sample = rig.feedback;
            if matches!(rig.drive.state, FREEFALL | FLYING) && rig.in_range
                && let Some(v) = state.dom.raw_get(rig.drive.root, names.velocity).and_then(frame::vector_of)
            {
                sample.ground |= v.y <= rig.floor_velocity.y;
            }
            Some(sample)
        });
        let remote = if engine.options.physics && engine.loopback.borrow().is_some() && let Some(part) = root {
            let body = super::joints::grid_root(state, reflection, part);
            super::ownership::remote(engine, state, body)
        } else { copied };
        if remote && engine.options.physics { release_controller(state, id); }
        let frame = Frame { root, remote, server: engine.options.server(), physical: if remote { None } else { physical }, obstacle: false };
        walk(state, reflection, names, id, root, delta);
        if state.dom.boolean(id, names.evaluate) == Some(false) {
            if let Some(control) = state.humanoids.control.clone() { control.borrow_mut().release(state, id); }
            return true;
        }
        let chair = if engine.options.physics && remote && let Some(root) = root {
            let (r15, legs) = rig_parts(state, reflection, names, id);
            super::physics::humanoid::observe_floor(engine, state, id, root, r15, legs)
        } else { frame.physical.and_then(|f| f.seat) };
        (frame, chair)
    };
    if frame.server && let Some(chair) = chair {
        super::physics::humanoid::seat::attach(engine, chair, id, true);
    }
    if !frame.server && leave_seat(engine, names, id, &frame) {
        return true;
    }
    let obstacle = !frame.remote && frame.physical.is_some() && auto_jumps(engine, names, id, frame.root, delta as f32);
    let frame = Frame { obstacle, ..frame };
    let next = decide(&mut engine.state.borrow_mut(), reflection, names, id, &frame);
    match next {
        Next::Stay if frame.physical.is_some() => {
            super::physics::humanoid::speed_event(&mut engine.state.borrow_mut(), id, super::physics::humanoid::SpeedReport::Change);
        }
        Next::Stay => {}
        Next::Start => {
            if !frame.remote {
                jump_taken(engine, names, id);
            }
            let mut state = engine.state.borrow_mut();
            state_event(&mut state, names, id, RUNNING, false);
            state_event(&mut state, names, id, RUNNING, true);
            let items = vec![names.item(RUNNING_NO_PHYSICS), names.item(RUNNING)];
            fire(&mut state, id, names.state_changed, items);
            send(engine, &mut state, names, id, RUNNING);
        }
        Next::Go(to) => go(engine, names, id, &frame, to),
        Next::Jump => {
            go(engine, names, id, &frame, JUMPING);
            // (leaving the ground is physics)
            if !engine.options.physics { engine.missing_unprompted("Humanoid", "Jump (the jump)"); }
        }
    }
    if engine.options.physics && !frame.remote {
        let face = frame.root.and_then(|root| face_camera(engine, names, id, root));
        sync_controller(engine, names, id, frame.root, face);
    }
    // (a server's dead Humanoid: its Health goes back to 0)
    if frame.server {
        let dead = engine.state.borrow().humanoids.kept.get(&id).is_some_and(|kept| kept.state == DEAD);
        if dead {
            drained(engine, id);
        }
    }
    true
}

enum Next {
    Stay,
    /// The first step of a Humanoid that stands: RunningNoPhysics to Running
    Start,
    Go(u8),
    /// A jump: to Jumping
    Jump,
}

/// What a Humanoid's step does next, one move a step (module documentation).
fn decide(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId, frame: &Frame) -> Next {
    let health = state.dom.number(id, K::Health as NameId).unwrap_or(100.0);
    let requires = state.dom.boolean(id, names.requires_neck) != Some(false);
    // (a neck once seen on a rig the other side moves stays noted below: nothing to look for again)
    let noted = frame.remote && state.humanoids.kept.get(&id).is_some_and(|kept| kept.neck && kept.necked);
    let has_neck = requires && !noted && frame.root.is_some() && neck(state, reflection, names, id);
    let lost = state.humanoids.kept.get_mut(&id).is_some_and(|kept| {
        if frame.remote {
            // (a neck lost on a rig the other side moves is kept for the death that side sends, or for this side's own step once it
            // has the rig: tools/parity/probes/loopback/neck_lost_replication.luau)
            (kept.neck, kept.necked) = (requires && (has_neck || kept.neck), requires && (has_neck || kept.necked));
            return false;
        }
        let lost = requires && !has_neck && kept.neck;
        (kept.neck, kept.necked) = (has_neck, has_neck || lost);
        lost
    });
    if frame.remote {
        // The simulation owner supplies movement states. The server still owns health and respawning.
        // A newly granted character can step before its first movement-state packet.
        // The reflection default (FallingDown) was never published by either owner.
        let published = if state.humanoids.control.is_some() { state.dom.at(id).stored(names.network_state) } else { state.dom.raw_get(id, names.network_state) };
        let sent = published.and_then(Value::as_enum).map(|item| reflection.enum_item_info(item).value as u8);
        let Some(kept) = state.humanoids.kept.get_mut(&id) else { return Next::Stay };
        kept.left_seat &= sent == Some(SEATED);
        if kept.left_seat {
            return Next::Stay;
        }
        let fresh = std::mem::take(&mut kept.fresh) && frame.root.is_some();
        kept.asked = None;
        if frame.server {
            kept.owned |= frame.root.is_some();
            kept.healthy = [frame.root.is_some() && health > 0.0, kept.healthy[0]];
            kept.lived |= kept.healthy[0];
            if kept.lived && health <= 0.0 && kept.enabled(DEAD) {
                return if kept.state == DEAD { Next::Stay } else { Next::Go(DEAD) };
            }
        }
        return match sent {
            Some(sent) if sent != kept.state && frame.root.is_some() && kept.enabled(sent) => Next::Go(sent),
            Some(RUNNING) | None if fresh && kept.state == RUNNING => Next::Start,
            _ => Next::Stay,
        };
    }
    let free = match frame.root {
        Some(root) if !state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) => free(state, reflection, names, root),
        _ => false,
    };
    let sit = state.dom.boolean(id, names.sit) == Some(true);
    let platform = state.dom.boolean(id, names.platform_stand) == Some(true);
    let mounted = frame.server && super::physics::humanoid::seat::part(state, id).is_some();
    let surfaced = state.humanoids.kept.get(&id).is_some_and(|kept| kept.state == SWIMMING && kept.jump)
        && frame.root.is_some_and(|root| super::physics::humanoid::swim::at_surface(state, names.cframe, root));
    let starts_wet = state.humanoids.control.is_some() && state.humanoids.kept.get(&id).is_some_and(|kept| kept.fresh)
        && in_water(state, reflection, names, id);
    let Some(kept) = state.humanoids.kept.get_mut(&id) else { return Next::Stay };
    kept.owned |= free || mounted;
    kept.healthy = [frame.root.is_some() && health > 0.0, kept.healthy[0]];
    let moves = kept.owned && frame.root.is_some();
    let asked = kept.asked.take().filter(|_| moves).map(|asked| if matches!(asked, RUNNING_NO_PHYSICS | STRAFING_NO_PHYSICS) { RUNNING } else { asked });
    if frame.root.is_none() && kept.fresh {
        return Next::Stay;
    }
    let fresh = std::mem::take(&mut kept.fresh);
    kept.lived |= frame.root.is_some() && health > 0.0;
    if let Some(asked) = asked.filter(|&asked| asked != NONE && asked != kept.state) {
        return Next::Go(asked);
    }
    if kept.state == DEAD {
        return Next::Stay;
    }
    if (kept.lived && health <= 0.0 || lost) && kept.enabled(DEAD) && (moves || frame.server) {
        return Next::Go(DEAD);
    }
    if frame.root.is_none() {
        return Next::Stay;
    }
    // (a jump: Jump set, from a state that takes one, the root free to move now and something to jump with; the last two read only
    // when the rest holds)
    let jump_state = matches!(kept.state, RUNNING | SEATED | PLATFORM_STANDING) || kept.state == CLIMBING && frame.physical.is_some_and(|s| s.ladder)
        || surfaced;
    let wants = (kept.jump || frame.obstacle) && moves && jump_state && kept.enabled(JUMPING);
    let kept = match frame.root {
        Some(root) if wants => {
            if self::free(state, reflection, names, root) && jump_power(state, names, id) > 0.0 {
                return Next::Jump;
            }
            let Some(kept) = state.humanoids.kept.get_mut(&id) else { return Next::Stay };
            kept
        }
        _ => kept,
    };
    let seat = sit && kept.enabled(SEATED);
    let stand = platform && kept.enabled(PLATFORM_STANDING);
    match kept.state {
        PHYSICS => return Next::Stay,
        // (a Humanoid this side does not move goes nowhere on its own from them)
        SEATED if moves && stand => return Next::Go(PLATFORM_STANDING),
        SEATED if moves && !sit => return Next::Go(RUNNING),
        SEATED if !sit && stand => return Next::Go(PLATFORM_STANDING),
        SEATED => return Next::Stay,
        PLATFORM_STANDING if seat => return Next::Go(SEATED),
        PLATFORM_STANDING if moves && !platform => return Next::Go(RUNNING),
        PLATFORM_STANDING => return Next::Stay,
        _ if seat => return Next::Go(SEATED),
        _ if stand => return Next::Go(PLATFORM_STANDING),
        _ => {}
    }
    if !kept.owned && kept.state == RUNNING && kept.enabled(FALLING_DOWN) {
        return Next::Go(FALLING_DOWN);
    }
    if fresh {
        // (one put in the water swims from its first step, and never says Running: tools/parity/probes/studio_humanoid_swim.luau)
        return if starts_wet && moves && kept.enabled(SWIMMING) { Next::Go(SWIMMING) } else { Next::Start };
    }
    // (one that runs into water swims, however it stands: Feedback::next)
    let swims = kept.state == RUNNING && kept.enabled(SWIMMING) && frame.physical.is_some_and(|sensors| sensors.water);
    if moves && !swims && matches!(kept.state, RUNNING | LANDED | CLIMBING) && kept.enabled(FALLING_DOWN) && frame.physical.is_some()
        && upright(state, names, frame.root) < TOPPLES {
        return Next::Go(FALLING_DOWN);
    }
    let Some(kept) = state.humanoids.kept.get(&id) else { return Next::Stay };
    if moves && let Some(sensors) = frame.physical {
        if kept.state == GETTING_UP {
            return if kept.enabled(RUNNING) && upright(state, names, frame.root) > STANDS { Next::Go(RUNNING) } else { Next::Stay };
        }
        return sensors.next(kept.state, kept.disabled).map_or(Next::Stay, Next::Go);
    }
    match kept.state {
        _ if !moves => Next::Stay,
        GETTING_UP | CLIMBING => Next::Go(RUNNING),
        JUMPING => Next::Go(FREEFALL),
        SWIMMING => Next::Go(GETTING_UP),
        _ => Next::Stay,
    }
}

/// A Humanoid falls over when its step finds the root's up less than this much of the world's: held at 45.5 degrees of tilt it stands, at 45.6 it falls
/// (Studio 0.751, a play test's client and server alike: tools/parity/probes/studio_humanoid_falls_over.luau).
const TOPPLES: f32 = 0.7;

/// A Humanoid that gets up runs when its step finds the root's up more than this much of the world's: one held at a tilt, pitch or roll,
/// ran at 0.9007 and went on getting up at 0.8997, at 240 frames a second and at 26, and one with an anchored part got up for as long as
/// it lay tilted (the same probe).
const STANDS: f32 = 0.9;

/// How much of the world's up the root's is, by its CFrame and not its simulated body's, as it stands at the Humanoid's step: a script's turn after the last simulation counts,
/// before the Humanoid's own torque has righted it, and so does an anchored root's. 1 without a root.
fn upright(state: &State, names: &Names, root: Option<InstanceId>) -> f32 {
    root.map_or(1.0, |root| frame::affine_of(state.dom.raw_get(root, names.cframe)).matrix3.y_axis.y)
}

/// Moves a Humanoid to another state: what leaving and entering do, then the events.
fn go(engine: &Rc<Engine>, names: &Names, id: InstanceId, frame: &Frame, to: u8) {
    let (from, breaks) = {
        let mut state = engine.state.borrow_mut();
        let Some(kept) = state.humanoids.kept.get_mut(&id) else { return };
        (std::mem::replace(&mut kept.state, to), kept.owned && kept.healthy[1] && kept.necked)
    };
    if !frame.remote {
        for (left, switch) in [(SEATED, names.sit), (PLATFORM_STANDING, names.platform_stand)] {
            if from == left {
                crate::lua::instance::set_property(engine, id, switch, Value::Bool(false));
            }
        }
        jump_taken(engine, names, id);
    }
    if frame.server || !frame.remote {
        if to == DEAD {
            // (the side that looks after the corpse breaks them, and the other keeps them: neck_lost_replication)
            let decides = decides_corpse(engine, &mut engine.state.borrow_mut(), names, id);
            let holder = {
                let state = engine.state.borrow();
                let breaks = breaks && frame.root.is_some() && state.dom.boolean(id, names.break_joints) != Some(false) && decides;
                state.dom.at(id).parent.filter(|_| breaks)
            };
            if let Some(holder) = holder {
                parts::break_model_joints(engine, holder);
            }
            if frame.server {
                drained(engine, id);
            }
        }
        // (Physics too: Studio 0.751, recording physics-probes/eng-phys/humanoid_states/2026-12-17-063503-63ffe7)
        // (every change of state writes them, one between two states of the same flags too: studio_humanoid_falls_over.luau)
        if engine.options.physics && from != to && let Some(root) = frame.root {
            let (r15, breaks) = {
                let state = engine.state.borrow();
                (state.dom.raw_get(id, names.rig_type).and_then(Value::as_enum) == names.r15, state.dom.boolean(id, names.break_joints) != Some(false))
            };
            ragdoll::set_collisions(engine, id, r15, to, (to == DEAD && breaks).then_some(root));
        }
        if to == DEAD && breaks && engine.options.physics {
            engine.state.borrow_mut().humanoids.corpses.push(Corpse { id, holder: None, head: None, stale: true, joints: 0 });
        }
    }
    let mut state = engine.state.borrow_mut();
    if !frame.remote && engine.options.physics && (to == DEAD || from == DEAD && to == RUNNING) {
        super::physics::humanoid::death_floor(&mut state, &engine.reflection, id, to == DEAD);
    }
    state_events(&mut state, names, id, from, to);
    send(engine, &mut state, names, id, to);
    // (a player's character dead on a server loads again RespawnTime on: services/players.rs)
    if to == DEAD && frame.server {
        crate::services::players::humanoid_died(&mut state, id);
    }
}

/// MoveDirection set to none, with its Changed (MoveTo and a new WalkToPoint leave it so).
fn moved_none(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) {
    state.dom.exchange(id, names.move_direction, frame::vector_value(Vec3::ZERO));
    core::fire_computed_changed(state, reflection, id, names.move_direction);
}

/// A jump off a seat on the character's own client; whether it took the step. The client hears SeatPart, Sit, Jump, Seated(false, nil)
/// and StateChanged in that order in its next step, and the SeatWeld's removal and the seat's Occupant once its server let go (Studio
/// 0.751 through our own automation tool, a player on an anchored Seat). On an anchored seat the server moves the character, so the
/// client asks it to jump; on a loose one the client moves it and jumps itself (`decide`). A Jump the server set is the server's.
fn leave_seat(engine: &Rc<Engine>, names: &Names, id: InstanceId, frame: &Frame) -> bool {
    {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        let jumps = state.humanoids.kept.get(&id).is_some_and(|kept| kept.jump && !kept.jump_sent && kept.state == SEATED && kept.enabled(JUMPING));
        if !jumps || frame.root.is_none() || super::physics::humanoid::seat::part(state, id).is_none()
            || state.dom.number(id, K::Health as NameId).is_some_and(|health| health <= 0.0)
            || jump_power(state, names, id) <= 0.0 || !super::ownership::leave_seat(engine, state, id) {
            return false;
        }
        super::physics::humanoid::seat::left(engine, state, id);
        if !frame.remote {
            return false;
        }
        if let Some(kept) = state.humanoids.kept.get_mut(&id) {
            kept.left_seat = true;
        }
    }
    crate::lua::instance::set_property(engine, id, names.sit, Value::Bool(false));
    jump_taken(engine, names, id);
    go(engine, names, id, frame, JUMPING);
    true
}

/// A player's jump off its seat, on the server (world/ownership.rs): the seat lets go, and a character this side moves jumps.
pub(super) fn receive_leave_seat(engine: &Engine, state: &mut State, id: InstanceId) {
    if !super::physics::humanoid::seat::leave(state, id) { return; }
    let Some(names) = state.humanoids.names.clone() else { return };
    let Some(root) = stepped_root(state, &engine.reflection, &names, id) else { return };
    let body = joints::grid_root(state, &engine.reflection, root);
    if !super::ownership::remote(engine, state, body) && let Some(kept) = state.humanoids.kept.get_mut(&id) {
        kept.jump = true;
    }
}

/// Jump back to false at a move to another state (Changed when it was set).
fn jump_taken(engine: &Engine, names: &Names, id: InstanceId) {
    let set = engine.state.borrow().humanoids.kept.get(&id).is_some_and(|kept| kept.jump);
    if set {
        crate::lua::instance::set_property(engine, id, names.jump, Value::Bool(false));
    }
}

/// Whether AutoJumpEnabled makes Humanoid `id` jump at this step: "Currently, this property only works when" it is a player's
/// character and "The Player in question is using touch controls" (its reference page), which is the client's own player.
fn auto_jumps(engine: &Engine, names: &Names, id: InstanceId, root: Option<InstanceId>, delta: f32) -> bool {
    let touch = match engine.preferred_input.get() {
        Some(item) => item == "Touch",
        None => engine.profile().device.preferred_input() == Some("Touch"),
    };
    let (true, Some(player), Some(root)) = (touch, engine.world().local_player, root) else { return false };
    let (leap, at, group, character) = {
        let state = engine.state.borrow();
        let Some(character) = state.dom.at(id).parent else { return false };
        if state.dom.get(player).is_none()
            || state.dom.raw_get(player, names.character).and_then(Value::as_instance) != Some(character)
            || state.dom.boolean(id, names.auto_jump) == Some(false)
        {
            return false;
        }
        let Some(leap) = state.humanoids.control.as_ref().and_then(|control| control.borrow().leap(id)) else { return false };
        let group = match state.dom.raw_get(root, names.collision_group) {
            Some(Value::String(group)) => group.clone(),
            _ => "Default".into(),
        };
        (leap, frame::affine_of(state.dom.raw_get(root, names.cframe)), group, character)
    };
    let workspace = engine.world().workspace;
    let mut filter = super::query::Filter::default();
    filter.leave_out(&[character]);
    filter.collide_as(engine, workspace, group.as_bytes());
    leap.now(&at, delta, |frame, size, way| super::query::probe_box(engine, workspace, &filter, frame, size, way))
}

/// What a Humanoid jumps with: JumpPower with UseJumpPower, else JumpHeight.
fn jump_power(state: &State, names: &Names, id: InstanceId) -> f64 {
    let with_power = state.dom.boolean(id, names.use_jump_power) != Some(false);
    state.dom.number(id, if with_power { names.jump_power } else { names.jump_height }).unwrap_or(0.0)
}

/// The Humanoids in the Workspace whose assembly is one of `bodies`, each after that assembly's root (world/ownership.rs).
pub(super) fn moved_by(state: &mut State, reflection: &Reflection, bodies: &FxHashMap<InstanceId, u64>) -> Vec<(InstanceId, InstanceId)> {
    let Some(names) = state.humanoids.names.clone() else { return Vec::new() };
    let mut found = Vec::new();
    for place in 0..state.humanoids.placed.len() {
        let id = state.humanoids.placed[place];
        if let Some(root) = stepped_root(state, reflection, &names, id) {
            let body = super::joints::grid_root(state, reflection, root);
            if bodies.contains_key(&body) {
                found.push((body, id));
            }
        }
    }
    found
}

/// Whether the Humanoid is Dead on this side.
pub(super) fn is_dead(state: &State, id: InstanceId) -> bool {
    state.humanoids.kept.get(&id).is_some_and(|kept| kept.state == DEAD)
}

/// The state as a loopback run's server sends it to its client (NetworkHumanoidState, which no script reads and no Changed names).
fn send(engine: &Engine, state: &mut State, names: &Names, id: InstanceId, to: u8) {
    if engine.options.server() && engine.loopback.borrow().is_some() {
        core::raw_set_unsignalled(state, &engine.reflection, &engine.hooks.borrow(), id, names.network_state, names.item(to));
    }
}

/// The state of a Humanoid a client moves, its character's or an NPC's, on the server (world/ownership.rs); a dead Humanoid stays
/// dead.
pub(super) fn receive_state(engine: &Engine, state: &mut State, id: InstanceId, to: u8) {
    if to >= NONE { return; }
    if to != DEAD && state.dom.number(id, K::Health as NameId).is_some_and(|h| h <= 0.0)
        && state.humanoids.kept.get(&id).is_some_and(|k| k.lived && k.enabled(DEAD)) { return; }
    if let Some(names) = state.humanoids.names.clone() { send(engine, state, &names, id, to); }
}

/// A loopback client's movement command for its own character, on the server (world/ownership.rs): what Move sets, after the
/// direction was made a unit and turned on the client.
pub(super) fn receive_walk(engine: &Engine, state: &mut State, id: InstanceId, direction: Vec3, strength: f32) {
    let Some(names) = state.humanoids.names.clone() else { return };
    if direction != Vec3::ZERO { end_walk(state, id); }
    core::raw_set(state, &engine.reflection, &engine.hooks.borrow(), id, names.move_direction, frame::vector_value(direction));
    let kept = state.humanoids.kept.entry(id).or_default();
    kept.moving = direction != Vec3::ZERO;
    kept.move_fraction = strength;
}

fn release_controller(state: &mut State, id: InstanceId) {
    if let Some(control) = state.humanoids.control.clone() {
        control.borrow_mut().release(state, id);
    }
}

pub(super) fn root_part(state: &State, reflection: &Reflection, id: InstanceId) -> Option<InstanceId> {
    root_of(state, reflection, state.humanoids.names.as_ref()?, id)
}

fn rig_parts(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> (bool, [Option<InstanceId>; 2]) {
    let is_r15 = state.dom.raw_get(id, names.rig_type).and_then(Value::as_enum).is_some_and(|rig| Some(rig) == names.r15);
    let legs = if is_r15 { [None; 2] } else {
        [b"Left Leg".as_slice(), b"Right Leg".as_slice()].map(|name| state.dom.at(id).parent.and_then(|m| part_named(state, reflection, names, m, name)))
    };
    (is_r15, legs)
}

/// UserGameSettings.RotationType CameraRelative, which Roblox's camera scripts set for Shift Lock and in first person: from the frame's
/// Stepped handlers on, the root of the player's own character faces the way from the CurrentCamera to its Focus, flattened to the ground,
/// however far that is, standing, walking, falling, climbing, in PlatformStand, in the states Physics and FallingDown and anchored. It stays
/// where it is while it swims or sits, with AutoRotate off, and unless the camera's CameraSubject is its own Humanoid (its root, its head,
/// another part and none do not count). Gives the angle turned, whose rest the turning motor takes (physics/humanoid/motion.rs
/// `camera_turn`). Measured in Studio 0.751 play tests' clients (parity/rui_rotation_type_3 to _10, two takes each: turns of 5 to 170
/// degrees, a camera looking 80 degrees up and down). Not measured: a dead or ragdolled character (held here) and a leaning root (turned
/// about the vertical here).
fn face_camera(engine: &Engine, names: &Names, id: InstanceId, root: InstanceId) -> Option<f32> {
    let player = engine.world().local_player?;
    {
        let state = engine.state.borrow();
        let type_of = |settings| state.dom.raw_get(settings, names.rotation_type).and_then(Value::as_enum);
        if names.camera_relative.is_none() || type_of(state.humanoids.user_settings?) != names.camera_relative { return None; }
        let still = matches!(state.humanoids.kept.get(&id)?.state, DEAD | SEATED | SWIMMING | RAGDOLL);
        if still || state.dom.boolean(id, names.auto_rotate) == Some(false) { return None; }
        if crate::services::players::of_character(&state, state.dom.at(id).parent?) != Some(player) { return None; }
    }
    let camera = camera::current(engine)?;
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    let state = &mut *state;
    if state.dom.raw_get(camera, names.camera_subject).and_then(Value::as_instance) != Some(id) { return None; }
    let at = |name| frame::affine_of(state.dom.raw_get(camera, name)).translation;
    let way = Vec3::from(at(names.focus) - at(names.cframe)).with_y(0.0);
    // (a Focus straight above or below the camera: the root faces +Z, atan2's answer for two negative zeros)
    let look = if way == Vec3::ZERO { Vec3::Z } else { way.normalize_or_zero() };
    let mut pose = frame::affine_of(state.dom.raw_get(root, names.cframe));
    let forward = Vec3::from(pose.matrix3 * glam::Vec3A::NEG_Z).with_y(0.0).normalize_or_zero();
    if look == Vec3::ZERO || forward == Vec3::ZERO { return None; }
    let turn = forward.cross(look).y.atan2(forward.dot(look));
    let before = pose.matrix3;
    pose.matrix3 = if before.y_axis == glam::Vec3A::Y {
        glam::Mat3A::from_cols(glam::Vec3A::new(-look.z, 0.0, look.x), glam::Vec3A::Y, glam::Vec3A::from(-look))
    } else {
        glam::Mat3A::from_rotation_y(turn) * before
    };
    if turn != 0.0 && pose.matrix3 != before {
        // (no Changed event of the root tells of the turn: parity/rui_rotation_type_5)
        core::raw_set_unsignalled(state, &engine.reflection, &hooks, root, names.cframe, frame::cframe_value(&pose));
    }
    Some(turn)
}

fn sync_controller(engine: &Engine, names: &Names, id: InstanceId, root: Option<InstanceId>, face: Option<f32>) {
    let mut state = engine.state.borrow_mut();
    let state = &mut *state;
    let Some(control) = state.humanoids.control.clone() else { return };
    let Some(root) = root.filter(|_| state.humanoids.kept.get(&id).is_some_and(|k| k.owned)) else {
        control.borrow_mut().release(state, id);
        return;
    };
    let kept = &state.humanoids.kept[&id];
    let machine = kept.state;
    let can_support = machine != FREEFALL || kept.enabled(LANDED);
    let sampled_before_step = kept.floor_sampled;
    let (direction, strength) = if kept.walk.is_some() {
        let part = state.dom.raw_get(id, names.walk_to_part).and_then(Value::as_instance).filter(|&p| state.dom.get(p).is_some());
        let pos = Vec3::from(frame::affine_of(state.dom.raw_get(root, names.cframe)).translation);
        let direction = target(state, names, id, part).map_or(Vec3::ZERO, |p| Vec3::new(p.x - pos.x, 0.0, p.z - pos.z).normalize_or_zero());
        (direction, 1.0)
    } else {
        let direction = state.dom.raw_get(id, names.move_direction).and_then(frame::vector_of).unwrap_or(Vec3::ZERO);
        (direction, kept.move_fraction)
    };
    let walk = if direction == Vec3::ZERO { WalkInput { face, ..WalkInput::default() } } else { WalkInput { direction, strength, face } };
    if !control.borrow_mut().update_input(state, id, root, machine, walk, can_support) {
        let (is_r15, legs) = rig_parts(state, &engine.reflection, names, id);
        if sampled_before_step && control.borrow().index(id).is_none() {
            super::physics::humanoid::observe_floor(engine, state, id, root, is_r15, legs);
        }
        let input = super::physics::humanoid::Input { id, root, state: machine, can_support, walk, legs, is_r15,
            power_mode: state.dom.boolean(id, names.use_jump_power) != Some(false), jump: jump_power(state, names, id) as f32 };
        control.borrow_mut().sync(engine, state, input);
    }
    let own = engine.world().local_player.is_some_and(|player| state.dom.at(id).parent
        .is_some_and(|holder| crate::services::players::has_character(state, player, holder)));
    control.borrow_mut().follow(id, own);
}

/// Health to 0 (Changed, its signal and HealthChanged when it was not).
fn drained(engine: &Engine, id: InstanceId) {
    let health = engine.state.borrow().dom.number(id, K::Health as NameId).unwrap_or(100.0);
    if health != 0.0 {
        crate::lua::instance::set_property(engine, id, K::Health as NameId, Value::Number(0.0));
    }
}

// MoveTo

/// The world point a Humanoid walks to.
fn target(state: &State, names: &Names, id: InstanceId, part: Option<InstanceId>) -> Option<Vec3> {
    let point = state.dom.raw_get(id, K::WalkToPoint as NameId).and_then(frame::vector_of)?;
    Some(match part {
        Some(part) => frame::affine_of(state.dom.raw_get(part, names.cframe)).transform_point3(point),
        None => point,
    })
}

/// A walk starts, or its clock starts over, at what WalkToPoint and WalkToPart say; MoveDirection goes.
fn start_walk(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) {
    listed(state, reflection, names, id);
    let root = root_of(state, reflection, names, id);
    let humanoids = &mut state.humanoids;
    let kept = humanoids.kept.entry(id).or_default();
    kept.walk = Some(Walk { time: 0.0, root });
    // (and no MoveDirection: Changed after WalkToPoint's)
    let moving = std::mem::take(&mut kept.moving);
    humanoids.walking.retain(|&(_, walker)| walker != id);
    humanoids.walking.extend(root.map(|root| (root, id)));
    if moving {
        moved_none(state, reflection, names, id);
    }
}

fn end_walk(state: &mut State, id: InstanceId) {
    if let Some(kept) = state.humanoids.kept.get_mut(&id) {
        kept.walk = None;
    }
    state.humanoids.walking.retain(|&(_, walker)| walker != id);
}

/// One step of a walk: MoveToFinished when it ends.
fn walk(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId, root: Option<InstanceId>, delta: f64) {
    let Some(walk) = state.humanoids.kept.get(&id).and_then(|kept| kept.walk.as_ref()) else { return };
    let (time, was) = (walk.time + delta, walk.root);
    let Some(root) = root else {
        // (the root it walked with is lost; without one yet it waits)
        if was.is_some() {
            end_walk(state, id);
            fire(state, id, names.move_to_finished, vec![Value::Bool(true)]);
        }
        return;
    };
    let part = state.dom.raw_get(id, names.walk_to_part).and_then(Value::as_instance).filter(|&part| state.dom.get(part).is_some());
    let gone = part.is_some_and(|part| !in_workspace(state, reflection, names, part));
    let reached = || {
        let at = Vec3::from(frame::affine_of(state.dom.raw_get(root, names.cframe)).translation);
        target(state, names, id, part).is_some_and(|point| (point.x - at.x).hypot(point.z - at.z) < walk_reach(state, names, root))
    };
    // (the frames' times are sums of their durations: eight seconds of them can fall a rounding short)
    let ended = if gone || reached() {
        Some(true)
    } else if time >= WALK_SECONDS - 1e-6 {
        Some(false)
    } else {
        None
    };
    if let Some(reached) = ended {
        end_walk(state, id);
        fire(state, id, names.move_to_finished, vec![Value::Bool(reached)]);
        return;
    }
    let humanoids = &mut state.humanoids;
    if let Some(walk) = humanoids.kept.get_mut(&id).and_then(|kept| kept.walk.as_mut()) {
        walk.time = time;
        if walk.root != Some(root) {
            walk.root = Some(root);
            humanoids.walking.retain(|&(_, walker)| walker != id);
            humanoids.walking.push((root, id));
        }
    }
}

// Arguments and methods

/// A state argument: an item, a number cut toward zero, a name (an unknown one is None).
fn state_argument(lua: &Lua, engine: &Engine, names: &Names, args: &Args, at: usize, default: Option<u8>) -> Result<u8, Flow> {
    let value = args.get(at);
    if value.is_nil() {
        return match default {
            Some(default) => Ok(default),
            None => raise(format!("Argument {at} missing or nil")),
        };
    }
    match convert::coerce_enum_arg(lua, engine, names.states, value) {
        Some(item) => Ok(engine.reflection.enum_item_info(item).value as u8),
        None if matches!(value, LuaValue::String(_)) => Ok(NONE),
        None => raise(format!("Unable to cast {} to HumanoidStateType", camera::cast_name(engine, value))),
    }
}

/// SetStateEnabled's switch: a boolean, a number (0 is false) or a text of one in any case.
fn switch_argument(engine: &Engine, args: &Args, at: usize) -> Result<bool, Flow> {
    match args.get(at) {
        LuaValue::Nil => raise(format!("Argument {at} missing or nil")),
        LuaValue::Boolean(on) => Ok(*on),
        LuaValue::Number(number) => Ok(*number != 0.0),
        LuaValue::Integer(number) => Ok(*number != 0),
        LuaValue::String(text) if text.as_bytes().eq_ignore_ascii_case(b"true") => Ok(true),
        LuaValue::String(text) if text.as_bytes().eq_ignore_ascii_case(b"false") => Ok(false),
        other => raise(format!("Unable to cast {} to bool", camera::cast_name(engine, other))),
    }
}

fn change_state(lua: &Lua, engine: &Rc<Engine>, names: &Names, id: InstanceId, to: u8) -> Result<(), Flow> {
    if engine.state.borrow().dom.boolean(id, names.evaluate) == Some(false) {
        {
            let mut state = engine.state.borrow_mut();
            let state = &mut *state;
            let kept = state.humanoids.kept.entry(id).or_default();
            let from = kept.unevaluated.unwrap_or(RUNNING);
            if to != NONE {
                kept.unevaluated = Some(to);
                if to != from {
                    state_events(state, names, id, from, to);
                }
            }
        }
        // (its Sounds change with it, before the frame's rule looks at them: tools/parity/probes/loopback/character_sounds_water.luau)
        super::character_sounds::take_moves(engine, false);
        return Ok(());
    }
    let physical = {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        if !in_workspace(state, &engine.reflection, names, id) {
            return Ok(());
        }
        listed(state, &engine.reflection, names, id);
        let root = root_of(state, &engine.reflection, names, id);
        let owned = state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) || root.is_some_and(|root| free(state, &engine.reflection, names, root));
        state.humanoids.kept.entry(id).or_default().asked = Some(to);
        owned && root.is_some() && PHYSICAL.contains(&to)
    };
    if physical && !engine.options.physics && !crate::loopback::is_copy(engine, id) {
        engine.missing(lua, "Humanoid", "ChangeState (a state physics decides)")?;
    }
    Ok(())
}

fn take_damage(lua: &Lua, engine: &Rc<Engine>, names: &Names, id: InstanceId, args: &Args) -> Ret {
    let amount = camera::float_argument(lua, engine, args, 1)?;
    let health = {
        let state = engine.state.borrow();
        if protected(&state, &engine.reflection, names, id) {
            return Ok(none());
        }
        state.dom.number(id, K::Health as NameId).unwrap_or(100.0) as f32
    };
    let hurt = health - amount;
    if crate::lua::instance::set_property(engine, id, K::Health as NameId, Value::Number(f64::from(hurt))) {
        charge(engine, names, id, crate::cost::DAMAGE_TAKEN);
    }
    Ok(none())
}

fn move_to(lua: &Lua, engine: &Rc<Engine>, names: &Names, id: InstanceId, args: &Args) -> Ret {
    let part = parts::object_argument(args, 2)?;
    let point = parts::vector_argument(engine, args, 1)?;
    let reflection = &engine.reflection;
    let mut price = crate::cost::WALK_ASKED;
    let walks = {
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        let part = part.filter(|&part| reflection.class(state.dom.at(part).class).is_a(names.base_part));
        if part.is_some() {
            price = crate::cost::WALK_ASKED_PART;
        }
        core::raw_set(state, reflection, &hooks, id, names.walk_to_part, part.map_or(Value::Nil, Value::Instance));
        let local = match part {
            // (as CFrame:PointToObjectSpace takes it: the rotation's columns, not an inverse)
            Some(part) => {
                let at = frame::affine_of(state.dom.raw_get(part, names.cframe));
                let offset = point - Vec3::from(at.translation);
                Vec3::new(Vec3::from(at.matrix3.x_axis).dot(offset), Vec3::from(at.matrix3.y_axis).dot(offset), Vec3::from(at.matrix3.z_axis).dot(offset))
            }
            None => point,
        };
        let value = frame::vector_value(local);
        if !core::raw_set(state, reflection, &hooks, id, K::WalkToPoint as NameId, value) {
            // (its Changed fires though the point is the same)
            core::fire_computed_changed(state, reflection, id, K::WalkToPoint as NameId);
        }
        start_walk(state, reflection, names, id);
        // (a root free to move would walk, unless it is there)
        match root_of(state, reflection, names, id) {
            Some(root) if in_workspace(state, reflection, names, id) => {
                let at: Affine3A = frame::affine_of(state.dom.raw_get(root, names.cframe));
                let there = (point.x - at.translation.x).hypot(point.z - at.translation.z) < walk_reach(state, names, root);
                !there && (state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) || free(state, reflection, names, root))
            }
            _ => false,
        }
    };
    charge(engine, names, id, price);
    if walks && !engine.options.physics && !crate::loopback::is_copy(engine, id) {
        engine.missing(lua, "Humanoid", "MoveTo (the walk)")?;
    }
    Ok(none())
}

/// Humanoid:Move (module documentation). Its arguments were checked as a client checks them (lua/arguments.rs CHECKED_STAND_INS): a
/// Vector3 or a text of three parts or more, and a switch.
fn move_in(lua: &Lua, engine: &Rc<Engine>, names: &Names, id: InstanceId, args: &Args) -> Ret {
    let direction = match args.get(1) {
        LuaValue::String(text) => {
            let bytes = text.as_bytes();
            let mut parts = bytes.split(|byte| matches!(byte, b',' | b';')).map(|part| convert::leading_number(part).unwrap_or(0.0) as f32);
            Vec3::new(parts.next().unwrap_or(0.0), parts.next().unwrap_or(0.0), parts.next().unwrap_or(0.0))
        }
        other => super::vector_arg(other).unwrap_or(Vec3::ZERO),
    };
    let relative = match args.get(2) {
        LuaValue::Boolean(on) => *on,
        LuaValue::Integer(number) => *number != 0,
        LuaValue::Number(number) => *number != 0.0,
        LuaValue::String(text) => text.as_bytes().eq_ignore_ascii_case(b"true"),
        _ => false,
    };
    // (a walk under way ends without an event)
    if direction != Vec3::ZERO {
        end_walk(&mut engine.state.borrow_mut(), id);
    }
    let camera = if relative { camera::current(engine) } else { None };
    let reflection = &engine.reflection;
    let walks = {
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        if !crate::services::in_data_model(state, id) {
            return Ok(none());
        }
        let turned = match camera {
            Some(camera) => {
                let at = frame::affine_of(state.dom.raw_get(camera, names.cframe));
                // (the look as the rotation turns -z: a zero entry reads 0, not -0)
                camera_turned(Vec3::from(at.matrix3 * glam::Vec3A::NEG_Z), direction)
            }
            None => direction,
        };
        let walk = walk_input(turned, engine.options.physics);
        core::raw_set(state, reflection, &hooks, id, names.move_direction, frame::vector_value(walk.direction));
        let kept = state.humanoids.kept.entry(id).or_default();
        kept.moving = walk.direction != Vec3::ZERO;
        let moving = kept.moving;
        if engine.options.physics {
            kept.move_fraction = walk.strength;
            // (a loopback client's command for its own character reaches the server's Humanoid: world/ownership.rs)
            super::ownership::walk(engine, state, id, walk.direction, walk.strength);
        }
        // (a root free to move would walk that way)
        moving
            && in_workspace(state, reflection, names, id)
            && root_of(state, reflection, names, id).is_some_and(|root| state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) || free(state, reflection, names, root))
    };
    if walks && !engine.options.physics && !crate::loopback::is_copy(engine, id) {
        engine.missing(lua, "Humanoid", "Move (the walk)")?;
    }
    Ok(none())
}

/// MoveDirection and the analog strength consumed by the physics controller.
#[doc(hidden)]
pub fn walk_input(direction: Vec3, physics: bool) -> WalkInput {
    if !direction.is_finite() {
        return WalkInput::default();
    }
    let held = direction.clamp(Vec3::splat(-MOVE_LIMIT), Vec3::splat(MOVE_LIMIT));
    // (in this order, as the client sums it)
    let squared = held.x * held.x + held.y * held.y + held.z * held.z;
    if squared <= MOVE_DEAD {
        return WalkInput::default();
    }
    let length = squared.sqrt();
    let unit = held * (1.0 / length);
    // Both the gait endpoints and the earlier MoveDirection recordings resolve the
    // last bit of the bounded unit, including (1,1,0) and the 26.565-degree input.
    // (with physics off too: the unit made a unit again gives all 86 units a Studio 0.751 play test's client and server read,
    // 0.707106829 for (1, 1, 0) and 0.999999583, 0, 0.000999999582 for (1000, 0, 1) among them; humanoid_move.luau)
    let heading = if length > 1.0 { unit.normalize() } else { unit };
    let direction = heading.clamp_length_max(1.0);
    if !physics { return WalkInput { direction, strength: 1.0, face: None }; }
    let strength = if length > 1.0 { (held / length).length() } else { length };
    WalkInput { direction, strength, face: None }
}

/// A direction relative to a camera that looks along `look`: x to the right of the look flattened to the ground, -z along it, y
/// dropped; none when the look is straight up or down.
#[doc(hidden)]
pub fn camera_turned(look: Vec3, direction: Vec3) -> Vec3 {
    let squared = look.x * look.x + look.z * look.z;
    if squared <= 0.0 {
        return Vec3::ZERO;
    }
    let unit = 1.0 / squared.sqrt();
    let (x, z) = (look.x * unit, look.z * unit);
    Vec3::new(-z * direction.x + x * -direction.z, 0.0, x * direction.x + z * -direction.z)
}

/// Charges what a call spends on a Humanoid outside the Workspace, or in it.
fn charge(engine: &Engine, names: &Names, id: InstanceId, [loose, placed]: [f64; 2]) {
    let state = engine.state.borrow();
    let seconds = if in_workspace(&state, &engine.reflection, names, id) { placed } else { loose };
    state.sched.charge(seconds);
    crate::boundary::add_cost(seconds);
}

pub(super) fn install(engine: &Rc<Engine>) {
    let reflection = engine.reflection.clone();
    if engine.options.physics && !engine.options.edit_mode() {
        let control = super::physics::humanoid::install(engine);
        engine.state.borrow_mut().humanoids.control = control;
    }
    let Some(names) = Names::new(&reflection).map(Rc::new) else { return };
    let humanoid = names.humanoid;
    {
        let humanoids = &mut engine.state.borrow_mut().humanoids;
        (humanoids.names, humanoids.class) = (Some(names.clone()), Some(humanoid));
        humanoids.unsaved = UNSAVED.iter().filter_map(|text| reflection.name_id(text)).collect();
    }
    let mut behaviors = engine.behaviors.borrow_mut();
    let mut add = |text: &str, method: crate::services::MethodFn| {
        if let Some(name) = reflection.name_id(text) {
            behaviors.add_method(humanoid, name, method);
        }
    };
    let n = names.clone();
    add("TakeDamage", method(move |lua, engine, id, args| take_damage(lua, engine, &n, id, args)));
    let n = names.clone();
    add("GetState", method(move |lua, engine, id, _| {
        let (held, physical) = {
            let mut state = engine.state.borrow_mut();
            if engine.options.edit_mode() {
                (NONE, false)
            } else {
                listed(&mut state, &engine.reflection, &n, id);
                read_state(&state, &engine.reflection, &n, id)
            }
        };
        if physical && !engine.options.physics {
            engine.missing(lua, "Humanoid", "GetState (a state physics decides)")?;
        } else if engine.options.edit_mode() {
            engine.missing(lua, "Humanoid", "GetState")?;
        }
        match n.items[held as usize] {
            Some(item) => Ok(values([enum_item_value(lua, engine, item)?])),
            None => Ok(values([LuaValue::Nil])),
        }
    }));
    let n = names.clone();
    add("ChangeState", method(move |lua, engine, id, args| {
        let to = state_argument(lua, engine, &n, args, 1, Some(NONE))?;
        if engine.options.edit_mode() {
            engine.missing(lua, "Humanoid", "ChangeState")?;
        } else {
            change_state(lua, engine, &n, id, to)?;
        }
        Ok(none())
    }));
    let n = names.clone();
    add("SetStateEnabled", method(move |lua, engine, id, args| {
        let on = switch_argument(engine, args, 2)?;
        let of = state_argument(lua, engine, &n, args, 1, None)?;
        if of != NONE {
            let mut state = engine.state.borrow_mut();
            let kept = state.humanoids.kept.entry(id).or_default();
            kept.disabled = if on { kept.disabled & !(1 << of) } else { kept.disabled | 1 << of };
            fire(&mut state, id, n.state_enabled_changed, vec![n.item(of), Value::Bool(on)]);
        }
        Ok(none())
    }));
    let n = names.clone();
    add("GetStateEnabled", method(move |lua, engine, id, args| {
        let of = state_argument(lua, engine, &n, args, 1, None)?;
        let on = engine.state.borrow().humanoids.kept.get(&id).is_none_or(|kept| kept.enabled(of));
        Ok(values([LuaValue::Boolean(on)]))
    }));
    // Roblox's reference: an Avatar Settings rule can decide an R15 character's death collision; "every other part always returns
    // fallback", as a body part does while "the rules leave the normal Dead state in control", and r-engine has no such rules.
    // "Errors if part is nil."
    add("GetCanCollideOnDeath", method(move |_, engine, _, args| {
        if args.get(1).is_nil() {
            return raise("Argument 1 missing or nil");
        }
        Ok(values([LuaValue::Boolean(switch_argument(engine, args, 2)?)]))
    }));
    let n = names.clone();
    add("MoveTo", method(move |lua, engine, id, args| {
        if engine.options.edit_mode() {
            engine.missing(lua, "Humanoid", "MoveTo")?;
            return Ok(none());
        }
        move_to(lua, engine, &n, id, args)
    }));
    let n = names.clone();
    add("Move", method(move |lua, engine, id, args| move_in(lua, engine, &n, id, args)));
    // Player:Move calls the character's Humanoid:Move with the same arguments, after death too; with no character or no Humanoid
    // it warns and returns (three playing Studio 0.749 captures, loopback/player_move: the same 16 lines on each role).
    if let (Some(player), Some(character), Some(name)) = (reflection.class_id("Player"), reflection.name_id("Character"), reflection.name_id("Move")) {
        let n = names.clone();
        behaviors.add_method(player, name, method(move |lua, engine, player, args| {
            let model = engine.state.borrow().dom.raw_get(player, character).and_then(Value::as_instance);
            let Some(model) = model else {
                engine.warn("Player:Move called, but player currently has no character.");
                return Ok(none());
            };
            let target = engine.state.borrow().dom.find_child_of_class(model, humanoid);
            let Some(id) = target else {
                engine.warn("Player:Move called, but player currently has no humanoid.");
                return Ok(none());
            };
            move_in(lua, engine, &n, id, args)
        }));
    }
    // (the deprecated limbs read the rig; a write is cast and kept nowhere)
    for (text, leg) in [("Torso", None), ("LeftLeg", Some((&b"Left Leg"[..], &b"LeftUpperLeg"[..]))), ("RightLeg", Some((&b"Right Leg"[..], &b"RightUpperLeg"[..])))] {
        let Some(name) = reflection.name_id(text) else { continue };
        let n = names.clone();
        behaviors.add_getter(humanoid, name, getter(move |lua, engine, id| {
            let part = {
                let state = engine.state.borrow();
                match leg {
                    None => root_of(&state, &engine.reflection, &n, id),
                    Some((r6, r15)) => state.dom.at(id).parent.and_then(|holder| {
                        let rig = state.dom.raw_get(id, n.rig_type).and_then(Value::as_enum);
                        part_named(&state, &engine.reflection, &n, holder, if rig.is_some() && rig == n.r15 { r15 } else { r6 })
                    }),
                }
            };
            match part {
                Some(part) => Ok(instance_value(lua, engine, part)?),
                None => Ok(LuaValue::Nil),
            }
        }));
        behaviors.add_setter(humanoid, name, Rc::new(move |lua, engine, id, value| {
            let class = engine.state.borrow().dom.at(id).class;
            if let Some(info) = engine.reflection.class_property(class, name).cloned() {
                convert::coerce(lua, engine, &info, &value)?;
            }
            Ok(())
        }));
    }
    if let Some(name) = reflection.name_id("TargetPoint") {
        behaviors.add_setter(humanoid, name, Rc::new(move |lua, engine, id, value| {
            let class = engine.state.borrow().dom.at(id).class;
            let Some(info) = engine.reflection.class_property(class, name).cloned() else { return Ok(()) };
            let value = convert::coerce(lua, engine, &info, &value)?;
            let hooks = engine.hooks.borrow();
            core::raw_set_unsignalled(&mut engine.state.borrow_mut(), &engine.reflection, &hooks, id, name, value);
            Ok(())
        }));
    }
    if engine.options.physics && let (Some(floor), Some(air)) = (reflection.name_id("FloorMaterial"), reflection.enum_item("Material", "Air")) {
        let n = names.clone();
        behaviors.add_getter(humanoid, floor, getter(move |lua, engine, id| {
            let mut state = engine.state.borrow_mut();
            // Studio 0.751: two riders created with a new floor in PreSimulation
            // read Air and Concrete at PostSimulation. Only the first had read
            // the property before physics. Neither had a suspension force yet.
            if let Some(k) = state.humanoids.kept.get_mut(&id)
                && k.placed && k.fresh && !std::mem::replace(&mut k.floor_sampled, true)
                && state.dom.boolean(id, n.evaluate) != Some(false)
                && let Some(root) = root_of(&state, &engine.reflection, &n, id)
            {
                let (r15, legs) = rig_parts(&state, &engine.reflection, &n, id);
                super::physics::humanoid::observe_floor(engine, &mut state, id, root, r15, legs);
            }
            let material = state.dom.raw_get(id, floor).and_then(Value::as_enum).unwrap_or(air);
            drop(state);
            Ok(enum_item_value(lua, engine, material)?)
        }));
    }
    if let Some(root) = reflection.name_id("RootPart") {
        let n = names.clone();
        behaviors.add_getter(humanoid, root, getter(move |lua, engine, id| {
            let root = root_of(&engine.state.borrow(), &engine.reflection, &n, id);
            match root {
                Some(root) => Ok(instance_value(lua, engine, root)?),
                None => Ok(LuaValue::Nil),
            }
        }));
    }
    drop(behaviors);

    let mut hooks = engine.hooks.borrow_mut();
    let edit = engine.options.edit_mode();
    let watched = [names.cframe, K::Health as NameId, K::MaxHealth as NameId, K::WalkToPoint as NameId, names.jump];
    // Quiet CFrame writes cannot end MoveTo. Velocity names are ignored.
    hooks.add_non_motion_hook(&watched, Box::new(move |state, id, name| property_changed(state, &reflection, &names, id, name, edit)));
    hooks.instance_freed.push(Box::new(|state, id| {
        release_controller(state, id);
        let humanoids = &mut state.humanoids;
        if humanoids.kept.remove(&id).is_some() {
            humanoids.placed.retain(|&placed| placed != id);
        }
        humanoids.walking.retain(|&(root, walker)| root != id && walker != id);
    }));
}

/// A script wrote a Humanoid's WalkToPoint the point it holds: as a new point, a walk starts over and MoveDirection goes, with no
/// WalkToPoint Changed (Studio 0.751, a play test's client and server: tools/parity/probes/humanoid_move.luau `walktopoint the same`)
pub(crate) fn point_rewritten(engine: &Engine, state: &mut State, id: InstanceId) {
    let Some(names) = state.humanoids.names.clone() else { return };
    property_changed(state, &engine.reflection, &names, id, K::WalkToPoint as NameId, engine.options.edit_mode());
}

/// A property changed: Health and MaxHealth fire HealthChanged, a script's move of a walking root ends its walk, a WalkToPoint
/// starts one and leaves no MoveDirection, and Jump is kept for the step.
fn property_changed(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId, name: NameId, edit: bool) {
    if name == names.cframe {
        if !state.humanoids.walking.is_empty() && !state.quiet_write {
            while let Some(&(_, walker)) = state.humanoids.walking.iter().find(|&&(root, _)| root == id) {
                end_walk(state, walker);
                fire(state, walker, names.move_to_finished, vec![Value::Bool(false)]);
            }
        }
        return;
    }
    if name == names.jump {
        if state.dom.at(id).class == names.humanoid {
            let on = state.dom.boolean(id, name) == Some(true);
            let sent = on && state.collection.tools.receiving();
            let kept = state.humanoids.kept.entry(id).or_default();
            (kept.jump, kept.jump_sent) = (on, sent);
        }
        return;
    }
    let health = name == K::Health as NameId;
    let max = name == K::MaxHealth as NameId;
    let point = name == K::WalkToPoint as NameId;
    if !(health || max || point) || state.dom.at(id).class != names.humanoid {
        return;
    }
    if point {
        // (a new point leaves no MoveDirection, its Changed after WalkToPoint's; the point it holds written again does too:
        // point_rewritten)
        if !edit {
            start_walk(state, reflection, names, id);
        } else if let Some(kept) = state.humanoids.kept.get_mut(&id).filter(|kept| kept.moving) {
            kept.moving = false;
            moved_none(state, reflection, names, id);
        }
        return;
    }
    let now = state.dom.number(id, K::Health as NameId).unwrap_or(100.0);
    if !edit {
        listed(state, reflection, names, id);
        if health && now > 0.0 {
            state.humanoids.kept.entry(id).or_default().lived = true;
        }
    }
    fire(state, id, names.health_changed, vec![Value::Number(now)]);
}
