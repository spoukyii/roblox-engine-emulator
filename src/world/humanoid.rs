//! Humanoids without a physics solver: health and death, the states a script asks for, and MoveTo's clock. Measured in
//! roblox-sim's 0.747.0.7471481 playing client and server, script identity 2 (tools/parity/probes/humanoid_damage.luau,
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
//!   MoveToFinished fires true with the root within 1 stud of the point across the ground (under it, the height left out), with the
//!   part gone from the Workspace, or with the root lost, and false when the clock has run out; it fires false at once when a script
//!   moves the root (a CFrame changed, to the point itself too). Writing WalkToPoint starts a walk too, WalkToPart does not, Move in
//!   some direction ends one without an event; death, anchoring and EvaluateStateMachine change nothing about it.
//! - **Move** sets MoveDirection in the call (and its Changed) for a Humanoid in the DataModel; outside it the call changes nothing.
//!   The direction with a NaN or an infinite component is none; otherwise each component is held to ±1e6 and the result is its unit
//!   in float32 (each component times 1 / sqrt of the squared length), none when the squared length is 1e-5 or less. Relative to the
//!   camera, the Workspace's CurrentCamera's look flattened to the ground and made a unit is forward and (-forward.z, 0, forward.x)
//!   right: the direction's x goes right and its -z forward, its y is dropped (a camera that looks straight up or down leaves none).
//!   MoveDirection stays until the next Move, MoveTo or WalkToPoint write, which set it to none after WalkToPoint's Changed (a
//!   client's write of the point it holds too, ree's not); death, Sit, EvaluateStateMachine and leaving the Workspace leave it, and
//!   a clone starts without it.
//!   (tools/parity/probes/humanoid_move.luau; the unit's last bit differs in about 1 direction of 25, and a camera's turn by up to
//!   1e-6 near a vertical look: docs/engine.md.)
//! - **Jump** is kept as written until the step takes it: every move to another state at the step sets it false first (after Sit and
//!   PlatformStand go off, before a death's joints and the events), the first step's too. A Humanoid this side moves jumps at its
//!   step when Jump is set, its root's assembly holds no anchored part now, it stands (Running, Seated or PlatformStanding), Jumping
//!   is switched on and it has something to jump with (JumpPower with UseJumpPower, else JumpHeight, above 0): after a request and a
//!   death, before Sit and PlatformStand and the first step's start. Coming into the Workspace sets Jump false.
//!   (tools/parity/probes/humanoid_jump.luau)
//! - **Torso, LeftLeg and RightLeg** (deprecated) read the RootPart and the BasePart named "Left Leg" and "Right Leg" (R15:
//!   "LeftUpperLeg" and "RightUpperLeg") directly under the Humanoid's parent, wherever it is; a write is cast and changes nothing,
//!   no Changed. (tools/parity/probes/humanoid_limbs.luau)
//!
//! What a client does beyond this is physics: which state a character that is free to move goes to next (Freefall, Landed, Climbing,
//! Swimming, getting up), and the walk. ree does not simulate it: such a character stands where it is, its state stays where the
//! rules above leave it, and a read of it, a request for one, a MoveTo or a Move that would walk and a jump report themselves (Output
//! `missing`: "Humanoid.GetState (a state physics decides)", "Humanoid.ChangeState (a state physics decides)", "Humanoid.MoveTo (the
//! walk)", "Humanoid.Move (the walk)", "Humanoid.Jump (the jump)").

use std::rc::Rc;

use glam::{Affine3A, Vec3};
use mlua::prelude::*;
use rustc_hash::FxHashMap;

use super::{camera, frame, joints, parts};
use crate::{
    ClassId, Engine, InstanceId, K, NameId, Reflection, State, instance as core,
    lua::{Args, Flow, Ret, convert, enum_item_value, instance_value, none, raise, values},
    reflection::{EnumId, EnumItemId},
    scheduler::Muted,
    services::{getter, method},
    value::Value,
};

#[cfg(test)]
#[path = "humanoid_tests.rs"]
mod tests;

// Enum.HumanoidStateType's values
const FALLING_DOWN: u8 = 0;
const RAGDOLL: u8 = 1;
const GETTING_UP: u8 = 2;
const JUMPING: u8 = 3;
const SWIMMING: u8 = 4;
const FREEFALL: u8 = 5;
const FLYING: u8 = 6;
const LANDED: u8 = 7;
const RUNNING: u8 = 8;
const RUNNING_NO_PHYSICS: u8 = 10;
const STRAFING_NO_PHYSICS: u8 = 11;
const CLIMBING: u8 = 12;
const SEATED: u8 = 13;
const PLATFORM_STANDING: u8 = 14;
const DEAD: u8 = 15;
const PHYSICS: u8 = 16;
const NONE: u8 = 18;

/// How long a MoveTo walks before MoveToFinished(false), and how near the point ends it (measured: 0.99 studs does, 1 does not)
const WALK_SECONDS: f64 = 8.0;
const WALK_REACH: f32 = 1.0;

/// Move's hold on each component of a direction, and the squared length at or below which it is none (measured: 0.003162 is,
/// 0.0031623 is not)
const MOVE_LIMIT: f32 = 1e6;
const MOVE_DEAD: f32 = 1e-5;

/// The properties a place does not save, which a clone starts without (measured; Health is saved as Health_XML and copied)
const UNSAVED: [&str; 8] = ["WalkToPoint", "WalkToPart", "PlatformStand", "Sit", "Jump", "MoveDirection", "CameraOffset", "TargetPoint"];

/// The states physics moves a character on from (module documentation): asking for one reports itself.
const PHYSICAL: [u8; 8] = [FALLING_DOWN, RAGDOLL, JUMPING, SWIMMING, FREEFALL, FLYING, LANDED, CLIMBING];

/// What the rules read, interned once.
pub struct Names {
    humanoid: ClassId,
    workspace: ClassId,
    world_root: ClassId,
    base_part: ClassId,
    force_field: Option<ClassId>,
    cframe: NameId,
    anchored: NameId,
    rig_type: NameId,
    r15: Option<EnumItemId>,
    break_joints: NameId,
    requires_neck: NameId,
    evaluate: NameId,
    sit: NameId,
    platform_stand: NameId,
    walk_to_part: NameId,
    move_direction: NameId,
    jump: NameId,
    use_jump_power: NameId,
    jump_power: NameId,
    jump_height: NameId,
    network_state: NameId,
    health_changed: NameId,
    state_changed: NameId,
    state_enabled_changed: NameId,
    move_to_finished: NameId,
    /// Each state's own event by its value (Dead's is Died), the enum and its items
    events: [Option<NameId>; 19],
    states: EnumId,
    items: [Option<EnumItemId>; 19],
}

/// One Humanoid's state machine, kept from its first step or call on.
struct Kept {
    /// Listed for the step ([`Humanoids::placed`])
    placed: bool,
    state: u8,
    /// Not stepped with a root since it came into the Workspace
    fresh: bool,
    /// This side moves it (module documentation)
    owned: bool,
    /// Its Health was above 0 at this step, and at the one before: only then does a death break its joints
    healthy: [bool; 2],
    /// ChangeState's request, for the next step
    asked: Option<u8>,
    /// Seen alive: what can die
    lived: bool,
    /// Its neck was there at the last step
    neck: bool,
    /// The root and the neck (torso, head, joint) last found, kept while they still are what they were
    root: Option<InstanceId>,
    joint: Option<[InstanceId; 3]>,
    /// Cached `dom.structure_version` when `in_workspace` was confirmed true (`u64::MAX` = uncached)
    ws_ver: u64,
    /// Cached `(structure_version, name_version, humanoid_version)` for `root`
    root_ver: (u64, u32, u32),
    /// Cached `(structure_version, [torso_ver, head_ver, joint_ver], is_r15)` when `joint` was confirmed active
    neck_ver: (u64, [u32; 3], bool),
    /// Cached `(structure_version, write_version)` when `joint` was confirmed absent
    neck_none_ver: (u64, u64),
    /// Steady-state fast-path flags: valid when `ws_ver == structure_version` and `root_ver == (structure_version, name_version, inst.version)`
    steady_ready: bool,
    steady_requires_neck: bool,
    /// The state ChangeState set while EvaluateStateMachine is off
    unevaluated: Option<u8>,
    /// SetStateEnabled's switched-off states, a bit each
    disabled: u32,
    walk: Option<Walk>,
    /// Jump is set: the property as property_changed keeps it, read at each step
    jump: bool,
    /// MoveDirection is not none (Move alone sets it)
    moving: bool,
}

impl Default for Kept {
    fn default() -> Self {
        Kept {
            placed: false,
            state: RUNNING,
            fresh: true,
            owned: false,
            healthy: [false; 2],
            asked: None,
            lived: false,
            neck: false,
            root: None,
            joint: None,
            ws_ver: u64::MAX,
            root_ver: (u64::MAX, 0, 0),
            neck_ver: (u64::MAX, [0; 3], false),
            neck_none_ver: (u64::MAX, u64::MAX),
            steady_ready: false,
            steady_requires_neck: false,
            unevaluated: None,
            disabled: 0,
            walk: None,
            jump: false,
            moving: false,
        }
    }
}

impl Kept {
    fn enabled(&self, state: u8) -> bool {
        self.disabled & (1 << state) == 0
    }
}

/// A MoveTo under way.
struct Walk {
    /// The seconds stepped
    time: f64,
    /// The root it was last stepped with, or asked with
    root: Option<InstanceId>,
}

/// The engine's Humanoids (State.humanoids).
#[derive(Default)]
pub struct Humanoids {
    names: Option<Rc<Names>>,
    kept: FxHashMap<InstanceId, Kept>,
    /// Those in the Workspace, in the order they came
    placed: Vec<InstanceId>,
    /// The Humanoid class, for the walk of a tree that comes into the Workspace (gravity.rs)
    class: Option<ClassId>,
    /// What a clone of one does not copy (module documentation)
    unsaved: Vec<NameId>,
    /// The Workspace's first ones were listed (the first step)
    scanned: bool,
    /// The roots of the walks under way, and their Humanoids
    walking: Vec<(InstanceId, InstanceId)>,
}

impl Names {
    fn new(reflection: &Reflection) -> Option<Names> {
        let name = |text: &str| reflection.name_id(text);
        let states = reflection.enum_id("HumanoidStateType")?;
        let mut items = [None; 19];
        for (value, item) in items.iter_mut().enumerate() {
            *item = reflection.enums[states as usize].by_value.get(&(value as i64)).copied();
        }
        let mut events = [None; 19];
        for (state, event) in [
            (FALLING_DOWN, "FallingDown"), (RAGDOLL, "Ragdoll"), (GETTING_UP, "GettingUp"), (JUMPING, "Jumping"), (FREEFALL, "FreeFalling"),
            (FLYING, "FreeFalling"), (LANDED, "FreeFalling"), (RUNNING, "Running"), (SWIMMING, "Swimming"), (SEATED, "Seated"),
            (PLATFORM_STANDING, "PlatformStanding"), (DEAD, "Died"), (PHYSICS, "Ragdoll"),
        ] {
            events[state as usize] = name(event);
        }
        Some(Names {
            humanoid: reflection.class_id("Humanoid")?,
            workspace: reflection.class_id("Workspace")?,
            world_root: reflection.class_id("WorldRoot")?,
            base_part: reflection.class_id("BasePart")?,
            force_field: reflection.class_id("ForceField"),
            cframe: name("CFrame")?,
            anchored: name("Anchored")?,
            rig_type: name("RigType")?,
            r15: reflection.enum_item("HumanoidRigType", "R15"),
            break_joints: name("BreakJointsOnDeath")?,
            requires_neck: name("RequiresNeck")?,
            evaluate: name("EvaluateStateMachine")?,
            sit: name("Sit")?,
            platform_stand: name("PlatformStand")?,
            walk_to_part: name("WalkToPart")?,
            move_direction: name("MoveDirection")?,
            jump: name("Jump")?,
            use_jump_power: name("UseJumpPower")?,
            jump_power: name("JumpPower")?,
            jump_height: name("JumpHeight")?,
            network_state: name("NetworkHumanoidState")?,
            health_changed: name("HealthChanged")?,
            state_changed: name("StateChanged")?,
            state_enabled_changed: name("StateEnabledChanged")?,
            move_to_finished: name("MoveToFinished")?,
            events,
            states,
            items,
        })
    }

    fn item(&self, state: u8) -> Value {
        self.items.get(state as usize).copied().flatten().map_or(Value::Nil, Value::EnumItem)
    }
}

/// Whether an instance is in the Workspace's own world: its nearest WorldRoot is the Workspace.
fn in_workspace(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> bool {
    super::world_root_of(state, reflection, names.world_root, id).is_some_and(|world| reflection.class(state.dom.at(world).class).is_a(names.workspace))
}

/// A BasePart of that name directly under `holder`.
fn part_named(state: &State, reflection: &Reflection, names: &Names, holder: InstanceId, name: &[u8]) -> Option<InstanceId> {
    state.dom.children_of(holder).iter().copied().find(|&child| {
        let child = state.dom.at(child);
        child.name.as_bytes() == name && reflection.class(child.class).is_a(names.base_part)
    })
}

fn torso_name(state: &State, names: &Names, id: InstanceId) -> &'static [u8] {
    let rig = state.dom.raw_get(id, names.rig_type).and_then(Value::as_enum);
    if rig.is_some() && rig == names.r15 { b"UpperTorso" } else { b"Torso" }
}

/// Humanoid.RootPart (module documentation).
fn root_of(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> Option<InstanceId> {
    let holder = state.dom.get(id)?.parent?;
    part_named(state, reflection, names, holder, b"HumanoidRootPart").or_else(|| part_named(state, reflection, names, holder, torso_name(state, names, id)))
}

/// [`root_of`] at a step: cached by `(structure_version, name_version, humanoid_version)`, and still reuses a
/// previously found "HumanoidRootPart" while it stays under `holder` with that name.
fn stepped_root(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) -> Option<InstanceId> {
    let dom = &state.dom;
    let inst = dom.at(id);
    let holder = inst.parent;
    let ver = (dom.structure_version, dom.name_version, inst.version);
    if let Some(kept) = state.humanoids.kept.get(&id) {
        if kept.root_ver == ver {
            return kept.root;
        }
        if let Some(last) = kept.root
            && dom.get(last).is_some_and(|part| part.parent == holder && part.name.as_bytes() == b"HumanoidRootPart")
        {
            if let Some(kept) = state.humanoids.kept.get_mut(&id) {
                kept.root_ver = ver;
            }
            return Some(last);
        }
    }
    let root = root_of(state, reflection, names, id);
    if let Some(kept) = state.humanoids.kept.get_mut(&id) {
        kept.root = root;
        kept.root_ver = ver;
    }
    root
}

/// Whether the Humanoid's neck is there: a joint between its "Head" and its torso (the one last found, while it still is).
fn neck(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) -> bool {
    let Some(holder) = state.dom.at(id).parent else { return false };
    let rig = state.dom.raw_get(id, names.rig_type).and_then(Value::as_enum);
    let is_r15 = rig.is_some() && rig == names.r15;
    let torso: &'static [u8] = if is_r15 { b"UpperTorso" } else { b"Torso" };
    let struct_ver = state.dom.structure_version;
    let write_ver = state.dom.write_version;
    if let Some(kept) = state.humanoids.kept.get(&id) {
        if let Some([torso_part, head, joint]) = kept.joint {
            if let (Some(tp), Some(hp), Some(jp)) = (state.dom.get(torso_part), state.dom.get(head), state.dom.get(joint)) {
                let vers = [tp.version, hp.version, jp.version];
                if kept.neck_ver == (struct_ver, vers, is_r15) {
                    return true;
                }
                if tp.parent == Some(holder) && tp.name.as_bytes() == torso && hp.parent == Some(holder) && hp.name.as_bytes() == b"Head" {
                    let pair = joints::listed_pair(state, reflection, joint);
                    if pair == Some([torso_part, head]) || pair == Some([head, torso_part]) {
                        if let Some(kept) = state.humanoids.kept.get_mut(&id) {
                            kept.neck_ver = (struct_ver, vers, is_r15);
                        }
                        return true;
                    }
                }
            }
        } else if kept.neck_none_ver == (struct_ver, write_ver) {
            return false;
        }
    }
    let found = part_named(state, reflection, names, holder, torso).zip(part_named(state, reflection, names, holder, b"Head")).and_then(|(torso_part, head)| {
        joints::part_joints(state, reflection, torso_part)
            .iter()
            .find(|entry| entry.other == head)
            .map(|entry| [torso_part, head, entry.joint])
    });
    if let Some(kept) = state.humanoids.kept.get_mut(&id) {
        kept.joint = found;
        if let Some([t, h, j]) = found {
            kept.neck_ver = (struct_ver, [state.dom.at(t).version, state.dom.at(h).version, state.dom.at(j).version], is_r15);
            kept.neck_none_ver = (u64::MAX, u64::MAX);
    kept.steady_ready = false;
    kept.steady_requires_neck = false;
        } else {
            kept.neck_ver = (u64::MAX, [0; 3], false);
            kept.neck_none_ver = (struct_ver, write_ver);
        }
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

/// What a copy of an instance of `class` leaves out of its properties (a Humanoid's [`UNSAVED`]).
pub fn unsaved(state: &State, class: ClassId) -> &[NameId] {
    if Some(class) == state.humanoids.class { &state.humanoids.unsaved } else { &[] }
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
pub(super) fn entered(state: &mut State, reflection: &Reflection, node: InstanceId) {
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
    start_over(state, node);
}

/// A Humanoid in the Workspace starts over, stepped from the next step on.
fn start_over(state: &mut State, node: InstanceId) {
    let humanoids = &mut state.humanoids;
    let kept = humanoids.kept.entry(node).or_default();
    (kept.state, kept.fresh, kept.owned, kept.healthy, kept.asked) = (RUNNING, true, false, [false; 2], None);
    kept.ws_ver = u64::MAX;
    kept.root_ver = (u64::MAX, 0, 0);
    kept.neck_ver = (u64::MAX, [0; 3], false);
    kept.neck_none_ver = (u64::MAX, u64::MAX);
    kept.steady_ready = false;
    kept.steady_requires_neck = false;
    if !kept.placed {
        kept.placed = true;
        humanoids.placed.push(node);
    }
}

/// Lists a Humanoid in the Workspace that came without a walk of its tree (a level of a lazily made plan) when something is asked of it.
fn listed(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) {
    if !state.humanoids.kept.get(&id).is_some_and(|kept| kept.placed) && in_workspace(state, reflection, names, id) {
        start_over(state, id);
    }
}

/// The state GetState reads, and whether physics decides it in a client.
fn read_state(state: &State, reflection: &Reflection, names: &Names, id: InstanceId) -> (u8, bool) {
    let kept = state.humanoids.kept.get(&id);
    if state.dom.boolean(id, names.evaluate) == Some(false) {
        return (kept.and_then(|kept| kept.unevaluated).unwrap_or(FALLING_DOWN), false);
    }
    if !in_workspace(state, reflection, names, id) {
        return (NONE, false);
    }
    let Some(kept) = kept.filter(|kept| kept.placed) else { return (RUNNING, false) };
    (kept.state, kept.owned && !matches!(kept.state, DEAD | PHYSICS | SEATED | PLATFORM_STANDING))
}

fn fire(state: &mut State, id: InstanceId, event: NameId, args: Vec<Value>) {
    core::fire_event(state, id, event, args);
}

/// The event of a state left (`on` false) or entered: a speed for Running (0: nothing moves here), the switch for the others, none
/// for Swimming and Climbing at rest.
fn state_event(state: &mut State, names: &Names, id: InstanceId, of: u8, on: bool) {
    let Some(event) = names.events[of as usize] else { return };
    let args = match of {
        SWIMMING => return,
        RUNNING => vec![Value::Number(0.0)],
        DEAD => Vec::new(),
        SEATED => vec![Value::Bool(on), Value::Nil],
        _ => vec![Value::Bool(on)],
    };
    fire(state, id, event, args);
}

/// The events of a move from one state to another: the left one's, the entered one's, StateChanged.
fn state_events(state: &mut State, names: &Names, id: InstanceId, from: u8, to: u8) {
    if to == SWIMMING && let Some(event) = names.events[SWIMMING as usize] {
        fire(state, id, event, vec![Value::Number(0.0)]);
    }
    state_event(state, names, id, from, false);
    state_event(state, names, id, to, true);
    fire(state, id, names.state_changed, vec![names.item(from), names.item(to)]);
    // (a client's character sounds follow it: world/character_sounds.rs)
    super::character_sounds::moved(state, id, to);
}

/// The state GetState reads of Humanoid `id` (world/character_sounds.rs: a character's Sounds start from it)
pub(crate) fn state_now(state: &State, reflection: &Reflection, id: InstanceId) -> Option<u8> {
    let names = state.humanoids.names.as_deref()?;
    Some(read_state(state, reflection, names, id).0)
}

/// What one Humanoid's step has to do, as its properties stand.
struct Frame {
    root: Option<InstanceId>,
    /// A loopback run's client: the Humanoid is its server's
    copied: bool,
    server: bool,
}

/// The Humanoids' step (services/mod.rs: after PreAnimation's handlers, before Stepped's), in the order they came into the Workspace
/// (a client's own order changes from session to session).
pub(crate) fn step(engine: &Rc<Engine>, delta: f64) {
    let (names, mut placed) = {
        let mut state = engine.state.borrow_mut();
        let Some(names) = state.humanoids.names.clone() else { return };
        if !state.humanoids.scanned {
            state.humanoids.scanned = true;
            let workspace = engine.world().workspace;
            for node in state.dom.descendants(workspace) {
                let known = state.humanoids.kept.get(&node).is_some_and(|kept| kept.placed);
                if !known && state.dom.at(node).class == names.humanoid && in_workspace(&state, &engine.reflection, &names, node) {
                    start_over(&mut state, node);
                }
            }
        }
        if state.humanoids.placed.is_empty() {
            return;
        }
        (names, std::mem::take(&mut state.humanoids.placed))
    };
    let reflection = &engine.reflection;
    let server = engine.options.server();
    let has_loopback = engine.loopback.borrow().is_some();
    let muted = Muted::raise(&engine.state.borrow().sched.muted);
    let mut write = 0usize;
    let mut state_guard = Some(engine.state.borrow_mut());
    for i in 0..placed.len() {
        let id = placed[i];
        let copied = has_loopback && crate::loopback::is_copy(engine, id);
        let state = &mut **state_guard.get_or_insert_with(|| engine.state.borrow_mut());
        let Some(inst) = state.dom.get(id) else {
            if let Some(kept) = state.humanoids.kept.get_mut(&id) {
                kept.placed = false;
            }
            continue;
        };
        let struct_ver = state.dom.structure_version;
        let name_ver = state.dom.name_version;
        let inst_ver = inst.version;
        if !copied
            && let Some(kept) = state.humanoids.kept.get(&id)
            && kept.steady_ready
            && kept.state == RUNNING
            && kept.walk.is_none()
            && kept.asked.is_none()
            && !kept.jump
            && !kept.fresh
            && kept.ws_ver == struct_ver
            && kept.root_ver == (struct_ver, name_ver, inst_ver)
        {
            let neck_ok = if !kept.steady_requires_neck {
                !kept.neck
            } else if kept.neck {
                if let Some([t, h, j]) = kept.joint {
                    let dom = &state.dom;
                    matches!(
                        (dom.get(t), dom.get(h), dom.get(j)),
                        (Some(tp), Some(hp), Some(jp)) if kept.neck_ver.0 == struct_ver && kept.neck_ver.1 == [tp.version, hp.version, jp.version]
                    )
                } else {
                    false
                }
            } else {
                kept.joint.is_none() && kept.neck_none_ver == (struct_ver, state.dom.write_version)
            };
            if neck_ok {
                placed[write] = id;
                write += 1;
                continue;
            }
        }
        let ws_cached = state.humanoids.kept.get(&id).is_some_and(|kept| kept.ws_ver == struct_ver);
        if !ws_cached {
            if !in_workspace(state, reflection, &names, id) {
                if let Some(kept) = state.humanoids.kept.get_mut(&id) {
                    kept.placed = false;
                    kept.ws_ver = u64::MAX;
                }
                continue;
            }
            if let Some(kept) = state.humanoids.kept.get_mut(&id) {
                kept.ws_ver = struct_ver;
            }
        }
        let root = stepped_root(state, reflection, &names, id);
        if state.humanoids.kept.get(&id).is_some_and(|kept| kept.walk.is_some()) {
            walk(state, reflection, &names, id, root, delta);
        }
        if state.dom.boolean(id, names.evaluate) == Some(false) {
            placed[write] = id;
            write += 1;
            continue;
        }
        let frame = Frame { root, copied, server };
        let next = decide(state, reflection, &names, id, &frame);
        let needs_drain = server && state.humanoids.kept.get(&id).is_some_and(|kept| kept.state == DEAD);
        if !matches!(next, Next::Stay) || needs_drain {
            state_guard = None;
            match next {
                Next::Stay => {}
                Next::Start => {
                    if !frame.copied {
                        jump_taken(engine, &names, id);
                    }
                    let mut state = engine.state.borrow_mut();
                    state_event(&mut state, &names, id, RUNNING, false);
                    state_event(&mut state, &names, id, RUNNING, true);
                    let items = vec![names.item(RUNNING_NO_PHYSICS), names.item(RUNNING)];
                    fire(&mut state, id, names.state_changed, items);
                    send(engine, &mut state, &names, id, RUNNING);
                }
                Next::Go(to) => go(engine, &names, id, &frame, to),
                Next::Jump => {
                    go(engine, &names, id, &frame, JUMPING);
                    // (leaving the ground is physics)
                    engine.missing(None, "Humanoid", "Jump (the jump)");
                }
            }
            // (a server's dead Humanoid: its Health goes back to 0)
            if server {
                let dead = engine.state.borrow().humanoids.kept.get(&id).is_some_and(|kept| kept.state == DEAD);
                if dead {
                    drained(engine, id);
                }
            }
        }
        placed[write] = id;
        write += 1;
    }
    placed.truncate(write);
    drop(state_guard);
    drop(muted);
    let mut state = engine.state.borrow_mut();
    // (nothing above runs a script: what came meanwhile is none of them)
    placed.append(&mut state.humanoids.placed);
    state.humanoids.placed = placed;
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
    if frame.copied {
        // (a client's copy of a server's Humanoid: the state the server's is in)
        let sent = state.dom.raw_get(id, names.network_state).and_then(Value::as_enum).map(|item| reflection.enum_item_info(item).value as u8);
        let Some(kept) = state.humanoids.kept.get_mut(&id) else { return Next::Stay };
        let fresh = std::mem::take(&mut kept.fresh) && frame.root.is_some();
        kept.asked = None;
        return match sent {
            Some(sent) if sent != kept.state && frame.root.is_some() && kept.enabled(sent) => Next::Go(sent),
            Some(RUNNING) if fresh => Next::Start,
            _ => Next::Stay,
        };
    }
    let free = match frame.root {
        Some(root) if !state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) => free(state, reflection, names, root),
        _ => false,
    };
    let requires = state.dom.boolean(id, names.requires_neck) != Some(false);
    let has_neck = requires && frame.root.is_some() && neck(state, reflection, names, id);
    let sit = state.dom.boolean(id, names.sit) == Some(true);
    let platform = state.dom.boolean(id, names.platform_stand) == Some(true);
    let Some(kept) = state.humanoids.kept.get_mut(&id) else { return Next::Stay };
    kept.steady_ready = false;
    kept.owned |= free;
    kept.healthy = [frame.root.is_some() && health > 0.0, kept.healthy[0]];
    let moves = kept.owned && frame.root.is_some();
    let lost = kept.neck && !has_neck && requires;
    kept.neck = has_neck;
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
    let wants = kept.jump && moves && matches!(kept.state, RUNNING | SEATED | PLATFORM_STANDING) && kept.enabled(JUMPING);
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
        return Next::Start;
    }
    let next = match kept.state {
        _ if !moves => Next::Stay,
        GETTING_UP | CLIMBING => Next::Go(RUNNING),
        JUMPING => Next::Go(FREEFALL),
        SWIMMING => Next::Go(GETTING_UP),
        _ => Next::Stay,
    };
    if matches!(next, Next::Stay)
        && kept.owned
        && kept.state == RUNNING
        && kept.healthy == [true, true]
        && kept.lived
        && frame.root.is_some()
        && !kept.fresh
        && !kept.jump
        && kept.asked.is_none()
        && kept.walk.is_none()
        && !sit
        && !platform
    {
        kept.steady_ready = true;
        kept.steady_requires_neck = requires;
    } else {
        kept.steady_ready = false;
    }
    next
}

/// Moves a Humanoid to another state: what leaving and entering do, then the events.
fn go(engine: &Rc<Engine>, names: &Names, id: InstanceId, frame: &Frame, to: u8) {
    let (from, breaks) = {
        let mut state = engine.state.borrow_mut();
        let Some(kept) = state.humanoids.kept.get_mut(&id) else { return };
        (std::mem::replace(&mut kept.state, to), kept.owned && kept.healthy[1])
    };
    if !frame.copied {
        for (left, switch) in [(SEATED, names.sit), (PLATFORM_STANDING, names.platform_stand)] {
            if from == left {
                crate::lua::instance::set_property(engine, id, switch, Value::Bool(false));
            }
        }
        jump_taken(engine, names, id);
        if to == DEAD {
            let holder = {
                let state = engine.state.borrow();
                let breaks = breaks && frame.root.is_some() && state.dom.boolean(id, names.break_joints) != Some(false);
                state.dom.at(id).parent.filter(|_| breaks)
            };
            if let Some(holder) = holder {
                parts::break_model_joints(engine, holder);
            }
            if frame.server {
                drained(engine, id);
            }
        }
    }
    let mut state = engine.state.borrow_mut();
    state_events(&mut state, names, id, from, to);
    send(engine, &mut state, names, id, to);
    // (a player's character dead on a server loads again RespawnTime on: services/players.rs)
    if to == DEAD && frame.server && !frame.copied {
        crate::services::players::humanoid_died(&mut state, id);
    }
}

/// MoveDirection set to none, with its Changed (MoveTo and a new WalkToPoint leave it so).
fn moved_none(state: &mut State, reflection: &Reflection, names: &Names, id: InstanceId) {
    state.dom.exchange(id, names.move_direction, frame::vector_value(Vec3::ZERO));
    core::fire_computed_changed(state, reflection, id, names.move_direction);
}

/// Jump back to false at a move to another state (Changed when it was set).
fn jump_taken(engine: &Engine, names: &Names, id: InstanceId) {
    let set = engine.state.borrow().humanoids.kept.get(&id).is_some_and(|kept| kept.jump);
    if set {
        crate::lua::instance::set_property(engine, id, names.jump, Value::Bool(false));
    }
}

/// What a Humanoid jumps with: JumpPower with UseJumpPower, else JumpHeight.
fn jump_power(state: &State, names: &Names, id: InstanceId) -> f64 {
    let with_power = state.dom.boolean(id, names.use_jump_power) != Some(false);
    state.dom.number(id, if with_power { names.jump_power } else { names.jump_height }).unwrap_or(0.0)
}

/// The state as a loopback run's server sends it to its client (NetworkHumanoidState, which no script reads and no Changed names).
fn send(engine: &Engine, state: &mut State, names: &Names, id: InstanceId, to: u8) {
    if engine.options.server() && engine.loopback.borrow().is_some() {
        core::raw_set_unsignalled(state, &engine.reflection, &engine.hooks.borrow(), id, names.network_state, names.item(to));
    }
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
        target(state, names, id, part).is_some_and(|point| (point.x - at.x).hypot(point.z - at.z) < WALK_REACH)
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

fn change_state(lua: &Lua, engine: &Rc<Engine>, names: &Names, id: InstanceId, to: u8) {
    let physical = {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        if state.dom.boolean(id, names.evaluate) == Some(false) {
            let kept = state.humanoids.kept.entry(id).or_default();
            let from = kept.unevaluated.unwrap_or(RUNNING);
            if to != NONE {
                kept.unevaluated = Some(to);
                if to != from {
                    state_events(state, names, id, from, to);
                }
            }
            return;
        }
        if !in_workspace(state, &engine.reflection, names, id) {
            return;
        }
        listed(state, &engine.reflection, names, id);
        let root = root_of(state, &engine.reflection, names, id);
        let owned = state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) || root.is_some_and(|root| free(state, &engine.reflection, names, root));
        state.humanoids.kept.entry(id).or_default().asked = Some(to);
        owned && root.is_some() && PHYSICAL.contains(&to)
    };
    if physical && !crate::loopback::is_copy(engine, id) {
        engine.missing(Some(lua), "Humanoid", "ChangeState (a state physics decides)");
    }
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
                let there = (point.x - at.translation.x).hypot(point.z - at.translation.z) < WALK_REACH;
                !there && (state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) || free(state, reflection, names, root))
            }
            _ => false,
        }
    };
    charge(engine, names, id, price);
    if walks && !crate::loopback::is_copy(engine, id) {
        engine.missing(Some(lua), "Humanoid", "MoveTo (the walk)");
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
        let moved = walk_direction(turned);
        core::raw_set(state, reflection, &hooks, id, names.move_direction, frame::vector_value(moved));
        state.humanoids.kept.entry(id).or_default().moving = moved != Vec3::ZERO;
        // (a root free to move would walk that way)
        moved != Vec3::ZERO
            && in_workspace(state, reflection, names, id)
            && root_of(state, reflection, names, id).is_some_and(|root| state.humanoids.kept.get(&id).is_some_and(|kept| kept.owned) || free(state, reflection, names, root))
    };
    if walks && !crate::loopback::is_copy(engine, id) {
        engine.missing(Some(lua), "Humanoid", "Move (the walk)");
    }
    Ok(none())
}

/// The MoveDirection a Move in `direction` leaves: none for a NaN or an infinite component, else each component held to ±1e6 and
/// the unit of that in float32, none at a squared length of 1e-5 or less.
fn walk_direction(direction: Vec3) -> Vec3 {
    if !direction.is_finite() {
        return Vec3::ZERO;
    }
    let held = direction.clamp(Vec3::splat(-MOVE_LIMIT), Vec3::splat(MOVE_LIMIT));
    // (in this order, as the client sums it)
    let squared = held.x * held.x + held.y * held.y + held.z * held.z;
    if squared <= MOVE_DEAD {
        return Vec3::ZERO;
    }
    held * (1.0 / squared.sqrt())
}

/// A direction relative to a camera that looks along `look`: x to the right of the look flattened to the ground, -z along it, y
/// dropped; none when the look is straight up or down.
fn camera_turned(look: Vec3, direction: Vec3) -> Vec3 {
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
        if physical {
            engine.missing(Some(lua), "Humanoid", "GetState (a state physics decides)");
        } else if engine.options.edit_mode() {
            engine.missing(Some(lua), "Humanoid", "GetState");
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
            engine.missing(Some(lua), "Humanoid", "ChangeState");
        } else {
            change_state(lua, engine, &n, id, to);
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
    let n = names.clone();
    add("MoveTo", method(move |lua, engine, id, args| {
        if engine.options.edit_mode() {
            engine.missing(Some(lua), "Humanoid", "MoveTo");
            return Ok(none());
        }
        move_to(lua, engine, &n, id, args)
    }));
    let n = names.clone();
    add("Move", method(move |lua, engine, id, args| move_in(lua, engine, &n, id, args)));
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
    hooks.add_property_hook_for(&watched, Box::new(move |state, id, name| property_changed(state, &reflection, &names, id, name, edit)));
    hooks.instance_freed.push(Box::new(|state, id| {
        let humanoids = &mut state.humanoids;
        if humanoids.kept.remove(&id).is_some() {
            humanoids.placed.retain(|&placed| placed != id);
        }
        humanoids.walking.retain(|&(root, walker)| root != id && walker != id);
    }));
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
            state.humanoids.kept.entry(id).or_default().jump = on;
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
        // (a new point leaves no MoveDirection, its Changed after WalkToPoint's; the point it holds written again does too in a
        // client, which no hook here sees: WALKTOPOINT-SAME-MOVEDIRECTION)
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
