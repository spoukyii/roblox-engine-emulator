//! Free flight: an assembly in the Workspace with no anchored part and nothing that can collide flies from the
//! simulation step after it is there, as Roblox's physics moves it (play mode only: edit mode simulates nothing): under
//! Workspace.Gravity, at the velocity and with the spin a script gives any of its parts (AssemblyLinearVelocity or the legacy
//! Velocity, AssemblyAngularVelocity or RotVelocity; ApplyImpulse, ApplyImpulseAtPosition and ApplyAngularImpulse take effect
//! at its next step).
//!
//! Measured in a playing client (Studio 0.744; notes/macro flyprobe.luau, bodyprobe.luau): each step updates the
//! velocity, then moves the assembly by it (semi-implicit Euler), four steps of 1/240 s in an assembly's first simulated
//! frame and one of 1/60 s a frame after: a dropped part, a thrown spinning cube, a thrown spinning brick and a thrown welded
//! pair follow it within 0.0001 studs over their first ten frames, where the exact parabola r-engine flew was 0.25 studs off. A
//! velocity set on either part of a welded pair flies the pair; one set before the part is in the Workspace holds. Spin
//! turns an assembly about its centre of mass as a free rigid body: its angular momentum is kept while its inertia turns
//! with it, and decays 5.2% a second (a 2-stud cube spun at 6 rad/s read 5.995, 5.990, 5.903 and 5.800 at its 2nd, 3rd, 20th
//! and 40th frames). Mass is volume times density, CustomPhysicalProperties' or else the Material's (Plastic 0.7, Slate
//! 2.691, Metal 7.85, a 0.1-stud cube 0.0007, no minimum), a Ball's volume a sphere's, a mesh-less MeshPart's its box; a
//! Massless part's Mass reads 0 and adds nothing to its assembly's, but as the assembly's root (alone, anchored, the best of an
//! all-Massless assembly) or outside every world, where it weighs what it would (Studio 0.747, tools/parity/probes/
//! assembly_mass.luau, as an anchored assembly's AssemblyMass reading inf). An impulse is divided by the assembly's mass, an angular
//! one by its inertia (a cube's spin from ApplyAngularImpulse(m * (0, 4, 0)) read 6 rad/s less one frame's decay), and both
//! add to a velocity a script set.
//!
//! Measured in a capture Studio (presence, 2026-10-17): a 4 x 1 x 4 unanchored CanCollide-false Part
//! parented to the Workspace by a playtest's client, and an effect scene cloned there by the
//! client (its unanchored scene mesh), fall from their first frame at 196.2 studs/s² (37.5 studs
//! at 0.62 s, 99.8 at 0.99), near the character, 600 and 2,000 studs off, 2,048 up, the camera on
//! them or not; Run mode (the server) alike.
//!
//! A place that streams (Workspace.StreamingEnabled) simulates only near its replication foci: with
//! it on, the same client parts stand still 2,900 studs off and 1,104 off (StreamingTargetRadius
//! 1,024) and fall 905 off, the camera and its Focus moved onto them or not. The foci here: the
//! local character's PrimaryPart (else HumanoidRootPart), Player.ReplicationFocus and the parts
//! Player:AddReplicationFocus adds (a server sets them; a harness stands in); with none, nothing is
//! held (not measured). How far (`reach`, measured 2026-10-17 in a playtest client of a place with
//! StreamingTargetRadius 400, PauseOutsideLoadedArea, Opportunistic): an assembly whose bounding
//! sphere starts about a focus simulates while its centre's distance plus its radius stays within
//! the target radius cut to a whole 64 studs (384) for the character and a ReplicationFocus part, 32
//! less (352) for an added focus, and then stands still keeping its velocity (cubes 100-400 studs
//! froze at 384.0-384.15 and 351.6-352.3; an effect's 400-stud sphere cage about its focus anchor
//! falls 5.9 studs in 0.21 s in Studio, another's, 170, about 205); one that
//! starts clear of every focus falls on wherever it goes (4-stud cubes 300-380 out and a 200-stud one
//! 200 out past 530), and starts within that reach about the character (380 out does, 390 does not),
//! within the target radius about an added focus (400 out does).
//!
//! A server simulates every assembly, streaming or not: holding to foci is a client's (measured
//! 2026-11-30 on Roblox 0.747 server, a place with the game's streaming settings and one
//! without, four sessions: 4-stud cubes 600 studs over the character, beside a focus the server
//! added 3,000 studs off, 4,200 and 12,700 studs from every focus, a welded pair and mesh-less
//! MeshParts grown 4 and 70 times their InitialSize all fell alike from the same frame, owned by the
//! server; their client, as measured before, held its own copies past its reach and never received
//! the far ones).
//!
//! LockedToPart particles do not follow what physics moves (measured: four locked particles, their
//! emitters enabled or not, TimeScale 1 or 0.125, stayed where they were while their parts fell 27
//! studs; a CFrame write carries them): the recorder marks a part's motion from the frame physics
//! first moved it (`physicsFrom`), and a renderer leaves its locked particles behind from there.
//!
//! Not modelled: collisions (an assembly with a part that can collide stays where it is, as before), Humanoids (a part
//! beside one), constraints and body movers under its parts, FallenPartsDestroyHeight; the steps a client adds when a frame runs long (five 1/240 s steps in a slow
//! first frame) or the 1/120 s ones its adaptive stepping gave a fast thrown part for a while in one session; and a thrown
//! part without spin that took half a frame more of gravity on its third frame in one session (0.12 studs by its 11th).
//! With physics enabled, part_body uses a mesh's saved mass properties or those of its EditableMesh.
//! A mesh-less part and a saved mesh without mass fields take their mass and inertia from Size.

#[doc(hidden)]
pub use r_engine_kinds::world::gravity::compound;
pub(super) use compound::CompoundMass;

use std::rc::Rc;

use mlua::prelude::*;

use glam::{Affine3A, Mat3, Quat, Vec3};
use rustc_hash::FxHashMap;

use super::{frame, joints};

use crate::{Engine, Hooks, InstanceId, NameId, Reflection, State, reflection::EnumItemId, value::Value};

#[doc(hidden)]
pub use r_engine_solver::world::gravity::in_solver;
#[doc(hidden)]
pub use r_engine_kinds::world::gravity::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::gravity::in_engine;
#[doc(hidden)]
pub use r_engine_physics::world::gravity::in_physics;
#[doc(hidden)]
pub use r_engine_world::world::gravity::in_world;
#[doc(hidden)]
pub use r_engine_anim::world::gravity::in_anim;
#[doc(hidden)]
pub use r_engine_services::world::gravity::in_services;
pub(crate) use in_solver::LocalMass;
#[doc(hidden)]
pub use in_solver::{Body, FlightDrift, Motion};
pub(crate) use in_kinds::{
    Focus, MassParts, SinglePartFlight, flight_steps, physical_spin_damping,
};
use in_kinds::PendingImpulse;
pub use in_kinds::Gravity;
#[doc(hidden)]
pub use in_kinds::{Input, PartMap, Setup};
pub(crate) use in_engine::{
    Publication, hold, part_local_point, physical_properties, publish,
    publish_invalid_rotation, take_motion,
};
use in_engine::{massless, part_body, set_body};
pub(crate) use in_world::part_point;
use in_world::{from_root, write_motion};
use in_anim::motion_at;
pub(crate) use in_services::pivot_read;
use crate::dom::in_world::DomInWorld as _;

pub fn install(engine: &Rc<Engine>) {
    let reflection = &engine.reflection;
    let name = |text: &str| reflection.name_id(text);
    let class = |text: &str| reflection.class_id(text);
    let (Some(anchored), Some(can_collide), Some(cframe), Some(velocity), Some(gravity), Some(base_part), Some(world_root), Some(workspace)) = (
        name("Anchored"), name("CanCollide"), name("CFrame"), name("Velocity"), name("Gravity"),
        class("BasePart"), class("WorldRoot"), class("Workspace"),
    ) else {
        return;
    };
    let setup = Rc::new(Setup {
        anchored,
        can_collide,
        cframe,
        velocity,
        gravity,
        streaming: name("StreamingEnabled"),
        radius: name("StreamingTargetRadius"),
        character: name("Character"),
        primary_part: name("PrimaryPart"),
        focus: name("ReplicationFocus"),
        mesh_id: name("MeshId"),
        size: name("Size"),
        initial_size: name("InitialSize"),
        mesh_part: class("MeshPart"),
        base_part,
        world_root,
        workspace,
        humanoid: class("Humanoid"),
        attachment: class("Attachment"),
        movers: ["Constraint", "BodyMover"].iter().filter_map(|text| class(text)).collect(),
        assembly_linear: name("AssemblyLinearVelocity"),
        assembly_angular: name("AssemblyAngularVelocity"),
        rot_velocity: name("RotVelocity"),
        material: name("Material"),
        custom_physical: name("CustomPhysicalProperties"),
        variant: crate::derived::VariantNames::of(reflection),
        massless: name("Massless"),
        shape: name("Shape"),
        materials: crate::derived::MATERIAL_PHYSICAL_PROPERTIES.iter().filter_map(|&(name, values)| reflection.enum_item("Material", name).map(|id| (id, values))).collect(),
        ball: reflection.enum_item("PartType", "Ball"),
        cylinder: reflection.enum_item("PartType", "Cylinder"),
        wedge_shape: reflection.enum_item("PartType", "Wedge"),
        corner_shape: reflection.enum_item("PartType", "CornerWedge"),
        wedge_part: class("WedgePart"),
        corner_part: class("CornerWedgePart"),
    });
    engine.state.borrow_mut().gravity.setup = Some(setup.clone());
    let body_setup = setup.clone();
    let mut hooks = engine.hooks.borrow_mut();
    let entered = setup.clone();
    let legacy_flight = !engine.options.physics || engine.options.edit_mode();
    let reflection_for_parent = engine.reflection.clone();
    hooks.hierarchy_changed.push(Box::new(move |state, id, old, new| {
        // (a tree that was in the Workspace's world already, once the first step listed what was there, holds nothing to list:
        // its loose parts were listed as they came, or as they were let go there, and a step drops only what left or was anchored)
        let stayed = state.gravity.scanned
            && old.is_some_and(|old| {
                let Some(instance) = state.dom.get(old) else { return false };
                let world = if reflection_for_parent.class(instance.class).is_a(entered.world_root) {
                    Some(old)
                } else {
                    super::world_root_of(state, &reflection_for_parent, entered.world_root, old)
                };
                world.is_some_and(|world| reflection_for_parent.class(state.dom.at(world).class).is_a(entered.workspace))
            });
        if new.is_some() && !stayed && in_workspace(state, &reflection_for_parent, &entered, id) {
            let mut nodes = vec![id];
            nodes.extend(state.dom.descendants(id));
            for node in nodes {
                if legacy_flight {
                    note(state, &reflection_for_parent, &entered, node);
                }
                // (a Humanoid's state machine starts over)
                super::humanoid::entered(state, &reflection_for_parent, node, node != id);
            }
        }
    }));
    let reflection_for_property = engine.reflection.clone();
    if legacy_flight {
        let setup_anchored = setup.clone();
        let reflection_anchored = reflection_for_property.clone();
        hooks.add_property_hook_for(&[setup.anchored], Box::new(move |state, id, _| {
            if in_workspace(state, &reflection_anchored, &setup_anchored, id) {
                note(state, &reflection_anchored, &setup_anchored, id);
            }
        }));
    }
    let mut watched = Vec::with_capacity(5);
    watched.extend([setup.cframe, setup.velocity]);
    watched.extend([setup.assembly_linear, setup.assembly_angular, setup.rot_velocity].into_iter().flatten());
    hooks.add_gravity_stepping_property_hook(&watched, Box::new(move |state, id, name| {
        if state.gravity.stepping {
            return;
        }
        if legacy_flight && name == setup.anchored && in_workspace(state, &reflection_for_property, &setup, id) {
            note(state, &reflection_for_property, &setup, id);
        } else if name == setup.cframe && state.gravity.flight.contains_key(&id) {
            state.gravity.steered.insert(id, ());
        } else if name == setup.velocity || Some(name) == setup.assembly_linear {
            assign(state, &reflection_for_property, &setup, id, name, false);
        } else if Some(name) == setup.assembly_angular || Some(name) == setup.rot_velocity {
            assign(state, &reflection_for_property, &setup, id, name, true);
        }
    }));
    hooks.instance_freed.push(Box::new(|state, id| {
        state.ownership.forget(id);
        let gravity = &mut state.gravity;
        if gravity.listed.remove(&id) && gravity.loose.len() >= gravity.listed.len().saturating_mul(2) {
            gravity.compact_loose();
        }
        gravity.flight.remove(&id);
        gravity.steered.remove(&id);
        gravity.bounded.remove(&id);
        gravity.impulses.remove(&id);
        gravity.added.retain(|&(owner, focus)| owner != id && focus != id);
        gravity.bodies.remove(&id);
        gravity.stale.remove(&id);
        if gravity.moving.remove(&id).is_some() {
            state.joints.motion = !state.gravity.moving.is_empty();
        }
    }));
    drop(hooks);
    install_body(engine, &body_setup);

    // Player:AddReplicationFocus / RemoveReplicationFocus: the server's extra foci, which a harness calls in the client
    let Some(player_class) = reflection.class_id("Player") else { return };
    let mut behaviors = engine.behaviors.borrow_mut();
    if let Some(add) = name("AddReplicationFocus") {
        behaviors.add_method(player_class, add, crate::services::method(|_, engine, player, args| {
            if let Some(part) = args.instance(1) {
                let mut state = engine.state.borrow_mut();
                if !state.gravity.added.contains(&(player, part)) {
                    state.gravity.added.push((player, part));
                    if let Some(log) = state.loopback_log.as_mut() {
                        log.push(crate::loopback::replicate::Change::Focus);
                    }
                }
            }
            Ok(crate::lua::none())
        }));
    }
    if let Some(remove) = name("RemoveReplicationFocus") {
        behaviors.add_method(player_class, remove, crate::services::method(|_, engine, player, args| {
            if let Some(part) = args.instance(1) {
                let mut state = engine.state.borrow_mut();
                state.gravity.added.retain(|&pair| pair != (player, part));
                if let Some(log) = state.loopback_log.as_mut() {
                    log.push(crate::loopback::replicate::Change::Focus);
                }
            }
            Ok(crate::lua::none())
        }));
    }
}

/// Whether an instance is in the Workspace's own world (not a WorldModel's): its nearest WorldRoot, from the homes the dom
/// keeps (world/mod.rs world_root_of), is a Workspace. No walk up the tree, so each step asks it of every loose part.
fn in_workspace(state: &State, reflection: &Reflection, setup: &Setup, id: InstanceId) -> bool {
    super::world_root_of(state, reflection, setup.world_root, id).is_some_and(|world| reflection.class(state.dom.at(world).class).is_a(setup.workspace))
}

/// Lists an unanchored part for the step.
fn note(state: &mut State, reflection: &Reflection, setup: &Setup, id: InstanceId) {
    if !reflection.class(state.dom.at(id).class).is_a(setup.base_part) || state.dom.boolean(id, setup.anchored) != Some(false) {
        return;
    }
    if state.gravity.listed.insert(id) {
        state.gravity.loose.push(id);
    }
}

/// Whether anything but gravity acts on a part: it can collide, sits beside a Humanoid, or holds a
/// constraint or body mover (on itself or an attachment of it). `beside_humanoid` keeps, for one step, whether
/// each parent asked about holds a Humanoid, so a step looks through a parent's children once however many loose
/// parts it holds.
fn held(state: &State, reflection: &Reflection, setup: &Setup, part: InstanceId, beside_humanoid: &mut FxHashMap<InstanceId, bool>) -> bool {
    if state.dom.boolean(part, setup.can_collide) != Some(false) {
        return true;
    }
    if let (Some(humanoid), Some(parent)) = (setup.humanoid, state.dom.parent_of(part))
        && *beside_humanoid.entry(parent).or_insert_with(|| state.dom.find_child_of_class(parent, humanoid).is_some()) {
        return true;
    }
    let mover = |id: InstanceId| {
        let class = reflection.class(state.dom.at(id).class);
        setup.movers.iter().any(|&kind| class.is_a(kind))
    };
    state.dom.children_of(part).iter().any(|&child| {
        mover(child)
            || setup.attachment.is_some_and(|attachment| reflection.class(state.dom.at(child).class).is_a(attachment))
                && state.dom.children_of(child).iter().any(|&inner| mover(inner))
    })
}

/// A MeshPart without a mesh grown to 5 times its InitialSize or more on any axis, which a streaming
/// place's client never simulates (measured: an effect's FX.Emit part, saved mesh-less at InitialSize 1 and
/// Size 70, cloned in a streaming playtest's client, stands still at 70, 48, 5 and 70 x 1 x 1 and falls
/// at 4.5, 4 and 2, beside the character or 2,000 studs off once a focus reaches it, where a new
/// MeshPart of 70 and Parts of 70 fall; without streaming it falls).
fn unsimulated_in_stream(state: &State, setup: &Setup, part: InstanceId) -> bool {
    let (Some(mesh_part), Some(mesh_id), Some(size), Some(initial)) = (setup.mesh_part, setup.mesh_id, setup.size, setup.initial_size) else {
        return false;
    };
    if state.dom.at(part).class != mesh_part {
        return false;
    }
    let meshless = match state.dom.raw_get(part, mesh_id) {
        None => true,
        Some(value) => value.as_str().is_some_and(|text| text.is_empty()),
    };
    if !meshless {
        return false;
    }
    let vector = |value: Option<&Value>| match value {
        Some(Value::Vector3(v)) => Some(Vec3::new(v.x, v.y, v.z)),
        _ => None,
    };
    let (Some(initial), Some(size)) = (vector(state.dom.raw_get(part, initial)), vector(state.dom.raw_get(part, size))) else {
        return false;
    };
    initial.max_element() > 0.0 && (size / initial.max(Vec3::splat(1e-6))).max_element() >= 5.0
}

/// Where a streaming place simulates: its foci and target radius (None: everywhere). The character's
/// and Player.ReplicationFocus's reach is StreamingTargetRadius cut down to a whole 64 studs, an added
/// focus's 32 less (measured in a playtest client of a streaming place: target 400 holds
/// bounding spheres to 384 about the character and a ReplicationFocus part, 352 about one
/// AddReplicationFocus adds; target 1,024 to 1,024). A server simulates everywhere (module documentation).
pub(super) fn reach(state: &State, reflection: &Reflection, setup: &Setup, engine: &Engine, foci: &mut Vec<Focus>) -> Option<f32> {
    foci.clear();
    let world = engine.world();
    let streams = setup.streaming.is_some_and(|name| state.dom.boolean(world.workspace, name) == Some(true));
    if !streams || engine.options.server() {
        return None;
    }
    let radius = setup.radius.and_then(|name| state.dom.number(world.workspace, name)).unwrap_or(1024.0) as f32;
    let whole = (radius / 64.0).floor() * 64.0;
    let position = |id: InstanceId| {
        let alive = state.dom.get(id).is_some_and(|instance| reflection.class(instance.class).is_a(setup.base_part));
        alive.then(|| Vec3::from(frame::affine_of(state.dom.raw_get(id, setup.cframe)).translation))
    };
    let reference = |id: InstanceId, name: Option<NameId>| name.and_then(|name| state.dom.raw_get(id, name)).and_then(|value| value.as_instance());
    if let Some(player) = world.local_player {
        if let Some(character) = reference(player, setup.character).filter(|&id| state.dom.get(id).is_some()) {
            let root = reference(character, setup.primary_part).or_else(|| state.dom.find_child(character, b"HumanoidRootPart"));
            foci.extend(root.and_then(position).map(|at| Focus { at, reach: whole, added: false }));
        }
        foci.extend(reference(player, setup.focus).and_then(position).map(|at| Focus { at, reach: whole, added: false }));
    }
    foci.extend(state.gravity.added.iter().filter(|&&(player, _)| Some(player) == world.local_player).filter_map(|&(_, id)| position(id)).map(|at| Focus { at, reach: whole - 32.0, added: true }));
    (!foci.is_empty()).then_some(radius)
}

/// Player:RequestStreamAroundAsync on a server: `at` is a focus of the player's for a while ("The effect of this call will be
/// temporary", Roblox's documentation, which names no length: 10 seconds here)
pub(crate) fn request_focus(engine: &Engine, player: InstanceId, at: Vec3) {
    let mut state = engine.state.borrow_mut();
    let now = state.sched.heartbeat_count;
    state.gravity.requested.retain(|&(_, _, until)| until > now);
    state.gravity.requested.push((player, at, now + 600));
    if let Some(log) = state.loopback_log.as_mut() {
        log.push(crate::loopback::replicate::Change::Focus);
    }
}

/// An assembly's bounding sphere: each part's is its centre and half its Size's diagonal, whatever its
/// rotation (a turned sphere cage starts as its unturned size does); several are wrapped about
/// their centres' middle.
fn bounds(state: &State, setup: &Setup, component: &[InstanceId], spheres: &mut Vec<(Vec3, f32)>) -> (Vec3, f32) {
    spheres.clear();
    for &part in component {
        let centre = Vec3::from(frame::affine_of(state.dom.raw_get(part, setup.cframe)).translation);
        let radius = match setup.size.and_then(|name| state.dom.raw_get(part, name)) {
            Some(Value::Vector3(v)) => Vec3::new(v.x, v.y, v.z).length() * 0.5,
            _ => 0.0,
        };
        spheres.push((centre, radius));
    }
    let (low, high) = spheres.iter().fold((Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)), |(low, high), (centre, _)| (low.min(*centre), high.max(*centre)));
    let middle = (low + high) * 0.5;
    (middle, spheres.iter().map(|(centre, radius)| centre.distance(middle) + radius).fold(0.0, f32::max))
}

pub(super) fn within_reach(state: &mut State, setup: &Setup, component: &[InstanceId], part: InstanceId,
    reach_radius: Option<f32>, foci: &[Focus], spheres: &mut Vec<(Vec3, f32)>) -> bool {
    if let Some(radius) = reach_radius {
        if component.iter().any(|&other| unsimulated_in_stream(state, setup, other)) {
            return false;
        }
        // one that started about a focus is held to that focus's reach, one that started clear of
        // every focus falls on wherever it goes (measured: cubes about the character froze with
        // their velocity as centre distance + half diagonal passed 384, 4-stud ones and a 200-stud
        // one 200 off fell on past 530)
        let (centre, radius_of) = bounds(state, setup, component, spheres);
        let within = |focus: &Focus| focus.at.distance(centre) + radius_of <= focus.reach;
        let simulates = if state.gravity.flight.contains_key(&part) {
            !state.gravity.bounded.contains_key(&part) || foci.iter().any(within)
        } else {
            let starts = foci.iter().any(|focus| within(focus) || focus.added && focus.at.distance(centre) >= radius_of && focus.at.distance(centre) <= radius);
            if starts && foci.iter().any(|focus| focus.at.distance(centre) < radius_of) {
                for &member in component { state.gravity.bounded.insert(member, ()); }
            }
            starts
        };
        if !simulates {
            return false;
        }
    }
    true
}

/// Whether the simulation step has no part to list, drop or move (scheduler.rs skip_idle). `still` records the last step's result;
/// `record::run` only asks after a quiet frame, so the next step would find what the last one found (and hold anchored assemblies
/// where their roots are, unchanged).
#[doc(hidden)]
pub fn idle(state: &State) -> bool {
    let gravity = &state.gravity;
    gravity.setup.is_none() || (gravity.scanned && gravity.impulses.is_empty() && gravity.still)
}

/// The simulation step: every free assembly falls for `delta` seconds.
pub fn step(engine: &Engine, delta: f64) {
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    let Some(setup) = state.gravity.setup.clone() else { return };
    let reflection = &engine.reflection;
    let workspace = engine.world().workspace;
    if !state.gravity.scanned {
        state.gravity.scanned = true;
        for node in state.dom.descendants(workspace) {
            if in_workspace(&state, reflection, &setup, node) {
                note(&mut state, reflection, &setup, node);
            }
        }
    }
    if delta > 0.0 && !state.gravity.bodies.is_empty() {
        hold_anchored(&mut state, reflection, &setup);
    }
    if state.gravity.loose.is_empty() || delta <= 0.0 {
        state.gravity.still = state.gravity.loose.is_empty();
        return;
    }
    let g = Vec3::new(0.0, -(state.dom.number(workspace, setup.gravity).unwrap_or(196.2) as f32), 0.0);
    let mut foci = std::mem::take(&mut state.gravity.step_foci);
    let reach_radius = reach(&state, reflection, &setup, engine, &mut foci);
    let dt = delta as f32;
    let mut candidates = std::mem::take(&mut state.gravity.step_candidates);
    candidates.clear();
    candidates.extend_from_slice(&state.gravity.loose);
    let mut visited = std::mem::take(&mut state.gravity.step_visited);
    state.gravity.step_epoch = state.gravity.step_epoch.wrapping_add(1);
    if state.gravity.step_epoch == 0 {
        state.gravity.step_epoch = 1;
        visited.fill((0, 0));
    }
    let epoch = state.gravity.step_epoch;
    let mut beside_humanoid = std::mem::take(&mut state.gravity.step_humanoid);
    if !beside_humanoid.is_empty() {
        let held = beside_humanoid.len();
        crate::dom::clear_map(&mut beside_humanoid, held);
    }
    let mut gone = std::mem::take(&mut state.gravity.step_gone);
    gone.clear();
    let mut spheres = std::mem::take(&mut state.gravity.step_spheres);
    // (ready the joints index once for the whole step: gravity::step mutates no hierarchy or joints)
    if state.joints.created > 0 {
        joints::ready(&mut state, reflection);
    }
    let mut flew = false;
    for &part in &candidates {
        if visited.get(part.index as usize).copied() == Some((epoch, part.generation)) {
            continue;
        }
        if state.dom.get(part).is_none()
            || state.dom.boolean(part, setup.anchored) != Some(false)
            || (state.dom.home(part) != Some(workspace) && !in_workspace(&state, reflection, &setup, part))
        {
            gone.push(part);
            continue;
        }
        let linked = joints::linked_parts_and_anchored_ready(&mut state, reflection, part);
        let component = linked.as_slice();
        if matches!(linked, joints::Linked::Alone(_)) {
            if held(&state, reflection, &setup, part, &mut beside_humanoid) {
                continue;
            }
        } else {
            for &other in component {
                let slot = other.index as usize;
                if visited.len() <= slot {
                    visited.resize(slot + 1, (0, 0));
                }
                visited[slot] = (epoch, other.generation);
            }
            if linked.has_anchored() {
                continue;
            }
            if component.iter().any(|&other| state.dom.boolean(other, setup.anchored) != Some(false) || held(&state, reflection, &setup, other, &mut beside_humanoid)) {
                continue;
            }
        }
        if !within_reach(&mut state, &setup, component, part, reach_radius, &foci, &mut spheres) {
            continue;
        }
        flew = true;
        fly(&mut state, reflection, &hooks, &setup, component, part, g, dt);
    }
    state.gravity.still = gone.is_empty() && !flew;
    if !gone.is_empty() {
        let gravity = &mut state.gravity;
        for &part in &gone {
            gravity.listed.remove(&part);
            gravity.left_flight(part);
        }
        gravity.compact_loose();
    }
    candidates.clear();
    if candidates.capacity() <= 4096 {
        state.gravity.step_candidates = candidates;
    }
    state.gravity.step_visited = visited;
    state.gravity.step_humanoid = beside_humanoid;
    gone.clear();
    if gone.capacity() <= 4096 {
        state.gravity.step_gone = gone;
    }
    foci.clear();
    if foci.capacity() <= 256 {
        state.gravity.step_foci = foci;
    }
    spheres.clear();
    if spheres.capacity() <= 4096 {
        state.gravity.step_spheres = spheres;
    }
}

/// A part's volume, as its mass counts it.
pub(super) fn volume(state: &State, part: InstanceId) -> f32 {
    let setup = state.gravity.setup.as_ref().expect("installed gravity");
    let density = physical_properties(state, setup, part)[0];
    if density > 0.0 { part_body::<false>(state, setup, part).0 / density } else { 0.0 }
}

/// A part's Mass and GetMass(): its mass ([`part_body`]), or 0 when it is Massless in an assembly another part roots (a Massless
/// part alone, anchored, at the root of an all-Massless assembly or outside every world reads its mass: Studio 0.747, client and
/// server, tools/parity/probes/assembly_mass.luau).
fn own_mass(state: &mut State, reflection: &Reflection, setup: &Setup, part: InstanceId) -> f32 {
    let mass = part_body::<false>(state, setup, part).0;
    if massless(state, setup, part) && joints::root_part(state, reflection, part).is_some_and(|root| root != part) { 0.0 } else { mass }
}

/// What PhysicalProperties.new(material) gives, for a terrain cell of that material
pub(super) fn material_properties(setup: &Setup, material: EnumItemId) -> [f32; 6] {
    setup.materials.get(&material).copied().unwrap_or(crate::derived::MATERIAL_PHYSICAL_PROPERTIES[0].1)
}

/// Both 0.747 events/inertia takes give 0.006868132390 about X for the density-0.7 brick.
/// The rotated branch in welded-mesh-roots distinguishes the first row from the first column by one float step.
/// At a determinant of 1e-6 or less it is the cofactors alone, not divided by it: a small part's TorqueToAngularAcceleration reads
/// near nothing (Studio 0.751, client and server alike, tools/parity/probes/shape_torques.luau: undivided up to 2.0e-7, divided from
/// 7.6e-6 up). A solver's step takes [`finite_inverse_inertia`].
pub(super) fn inverse_inertia(inertia: Mat3) -> Mat3 {
    let cofactors = Mat3::from_cols(
        inertia.y_axis.cross(inertia.z_axis),
        inertia.z_axis.cross(inertia.x_axis),
        inertia.x_axis.cross(inertia.y_axis),
    );
    let determinant = inertia.row(0).dot(cofactors.row(0));
    if determinant.abs() <= 1e-6 {
        return cofactors.transpose();
    }
    cofactors.transpose() * determinant.recip()
}

/// The body of an assembly's parts (`assembly`, its root first: joints::assembly_parts), each counted as the assembly reads count
/// it (a Massless part but the root weighs nothing), its centre worked out about the root as they work it out (joints::mass_centre).
#[doc(hidden)]
pub fn body_of(state: &State, setup: &Setup, assembly: &[InstanceId]) -> Body {
    body_with_scratch(state, setup, assembly, &mut Vec::new(), |i, p| local_mass(state, setup, i, p))
}

pub(super) fn local_mass(state: &State, setup: &Setup, index: usize, part: InstanceId) -> LocalMass {
    if index > 0 && massless(state, setup, part) { (0.0, Mat3::ZERO, Vec3::ZERO) } else { part_body::<false>(state, setup, part) }
}

fn mass_part(at: Affine3A, (mass, own, centre): LocalMass) -> (Affine3A, Vec3, f32, Mat3) {
    let point = if centre == Vec3::ZERO { Vec3::from(at.translation) } else { at.transform_point3(centre) };
    (at, point, mass, own)
}

#[derive(Default)]
pub(super) struct TorqueParts {
    compound: CompoundMass,
    tensors: Vec<Mat3>,
}

pub(super) fn body_for_torque(state: &mut State, reflection: &Reflection, setup: &Setup, assembly: &[InstanceId], parts: &mut TorqueParts) -> Body {
    let Some(&root) = assembly.first() else { return body_properties::<true>(state, &[]); };
    let root_frame = frame::affine_of(state.dom.raw_get(root, setup.cframe));
    if assembly.len() == 1 {
        return body_properties::<true>(state, &[mass_part(root_frame, part_body::<true>(state, setup, root))]);
    }

    joint_body(state, reflection, setup, root, parts).world
}

/// The root-local reduction and its world image. Keeping both avoids
/// recovering an offset by subtracting rounded world points, or
/// inverting a new rotated inertia tensor every time the rig is rebuilt.
#[derive(Clone, Copy)]
pub(super) struct JointBody {
    pub world: Body,
    pub axes: Mat3,
    pub centre: Vec3,
    pub inertia: Mat3,
}

pub(super) fn joint_body(state: &mut State, reflection: &Reflection, setup: &Setup, root: InstanceId, parts: &mut TorqueParts) -> JointBody {
    let root_frame = frame::affine_of(state.dom.raw_get(root, setup.cframe));
    parts.compound.clear();
    parts.tensors.clear();
    joints::visit_assembly_edges(state, reflection, root, |state, part, edge, order| {
        let (mass, own, centre) = if edge.is_some() && massless(state, setup, part) {
            (0.0, Mat3::ZERO, Vec3::ZERO)
        } else { part_body::<true>(state, setup, part) };
        parts.compound.push(edge, centre, mass, order);
        parts.tensors.push(own);
    });
    let (mass, centre, _) = parts.compound.reduce();
    let inertia = parts.compound.inertia(&mut parts.tensors);
    let rotation = Mat3::from(root_frame.matrix3);
    let world = Body { mass, centre: root_frame.transform_point3(centre), inertia: rotation * inertia * rotation.transpose() };
    JointBody { world, axes: rotation, centre, inertia }
}

pub(super) fn body_for_blast(state: &State, setup: &Setup, assembly: &[InstanceId], parts: &mut MassParts) -> Body {
    body_with_scratch(state, setup, assembly, parts, |i, p| {
        if i > 0 && massless(state, setup, p) { (0.0, Mat3::ZERO, Vec3::ZERO) } else { part_body::<true>(state, setup, p) }
    })
}

pub(super) fn body_with_scratch(state: &State, setup: &Setup, assembly: &[InstanceId], parts: &mut MassParts,
    local: impl Fn(usize, InstanceId) -> LocalMass) -> Body {
    let sample = |i, part| mass_part(state.dom.part_frame(part, setup.cframe), local(i, part));
    if let [root] = assembly { return body_properties::<false>(state, &[sample(0, *root)]); }
    parts.clear();
    parts.extend(assembly.iter().enumerate().map(|(i, &part)| sample(i, part)));
    body_properties::<false>(state, parts)
}

/// Mass, centre and inertia expressed in the common frame of the supplied poses.
fn body_properties<const TORQUE: bool>(state: &State, parts: &[(Affine3A, Vec3, f32, Mat3)]) -> Body {
    let (mass, offset) = joints::mass_centre(state, parts.iter().map(|(_, point, part_mass, _)| (*point, *part_mass)));
    let origin = parts.first().map_or(Vec3::ZERO, |(_, point, ..)| *point);
    let centre = origin + offset;
    let mut inertia = Mat3::ZERO;
    for (at, point, part_mass, own) in parts.iter() {
        let rotation = Mat3::from(at.matrix3);
        let rotated = rotation * *own * rotation.transpose();
        if TORQUE {
            // In both massless-members takes the complete welded tetrahedron reads I*(1,2,-3)
            // as (8.2380943,38.761906,-62.428574). The shift uses the root-relative centre.
            let r = (*point - origin) - offset;
            inertia += compound::shifted(rotated, r, *part_mass);
        } else {
            inertia += rotated;
            let r = *point - centre;
            inertia += (Mat3::IDENTITY * r.length_squared() - Mat3::from_cols(r * r.x, r * r.y, r * r.z)) * *part_mass;
        }
    }
    Body { mass, centre, inertia }
}

/// A script set a part's velocity or spin: its assembly (not the parts welded to it beyond an anchored part: joints::assembly_parts)
/// takes it, as a client keeps an assembly's motion, the velocity of its root's position and its spin (Studio 0.747, client and
/// server, tools/parity/probes/assembly_mass.luau): AssemblyLinearVelocity is the velocity of its centre of mass (the root's plus
/// the spin across the centre's offset from the root: joints::assembly_frame), the legacy Velocity each part's own position's, and
/// AssemblyAngularVelocity and RotVelocity the spin, on each of its parts, anchored or not. AssemblyLinearVelocity sets the
/// centre's velocity and keeps the spin; Velocity sets the root's, whichever part it is written to; AssemblyAngularVelocity sets
/// the spin and keeps the centre's velocity; RotVelocity sets the spin and keeps the root's. Each is worked out in floats as the
/// client works it (a velocity written and a spin after it read back 1.99999988 for 2), so the written name reads back what the
/// client's does, not always what was written. The motion is the root's body's ([`Gravity::bodies`]): the write sets the root's alone,
/// as a client's does (a part welded to the root and split off later reads its own body, not the write: [`assemblies_changed`]). A
/// flying assembly flies on with it.
fn assign(state: &mut State, reflection: &Reflection, setup: &Setup, id: InstanceId, name: NameId, angular: bool) {
    if state.dom.get(id).is_none() || !reflection.class(state.dom.at(id).class).is_a(setup.base_part) {
        return;
    }
    let Some(value) = state.dom.raw_get(id, name).and_then(frame::vector_of) else { return };
    let flying = state.gravity.flight.contains_key(&id);
    // (a script's write sets the assembly: each other part of it costs a client 4.5 ns, cost.rs ASSEMBLY_VELOCITY_PART)
    if !state.quiet_write {
        let others = joints::assembly_size(state, reflection, id) - 1;
        if others > 0 {
            let work = others as f64 * crate::cost::ASSEMBLY_VELOCITY_PART;
            state.sched.charge(work);
            crate::boundary::add_cost(work);
        }
    }
    let (parts, offset) = joints::assembly_frame(state, reflection, id, |state, part| part_point(state, setup, part));
    let root = parts[0];
    let offset = from_root(state, setup, root, offset);
    let vector = |state: &State, part: InstanceId, name: Option<NameId>| name.and_then(|name| state.dom.raw_get(part, name)).and_then(frame::vector_of).unwrap_or(Vec3::ZERO);
    // (the motion before the write, from what it left: the root's Velocity is its position's, and of the two names of the spin the
    // one not written still holds it)
    let (at_root, spin) = if !angular {
        let spin = vector(state, id, setup.assembly_angular);
        (if name == setup.velocity { value } else { value - spin.cross(offset) }, spin)
    } else if Some(name) == setup.rot_velocity {
        (vector(state, root, Some(setup.velocity)), value)
    } else {
        // (the root's velocity moved by the change of spin across the centre's offset, which keeps the centre's: in that order, as a
        // client rounds it, 24 of 24 spin pairs where the other orders read a float step apart)
        let before = vector(state, id, setup.rot_velocity);
        (vector(state, root, Some(setup.velocity)) + (before - value).cross(offset), value)
    };
    if !joints::is_anchored(state, root) {
        let before = state.gravity.bodies.get(&root).copied().unwrap_or((Vec3::ZERO, Vec3::ZERO));
        state.ownership.velocity_written(root, before);
    }
    set_body(state, root, at_root, spin);
    write_motion(state, setup, &parts, offset, flying);
}

pub(super) fn restore_replica_velocity(state: &mut State, reflection: &Reflection, root: InstanceId, linear: Vec3, spin: Vec3) {
    let Some(setup) = state.gravity.setup.clone() else { return };
    let (parts, offset) = joints::assembly_frame(state, reflection, root, |s, p| part_point(s, &setup, p));
    if parts.first() != Some(&root) { return; }
    let offset = from_root(state, &setup, root, offset);
    set_body(state, root, linear, spin);
    write_motion(state, &setup, &parts, offset, false);
}

/// Apply an authoritative root frame to every rigid member using the ordinary physics writeback.
pub(super) fn receive_motion(engine: &Engine, state: &mut State, root: InstanceId, target: Affine3A, linear: Vec3, omega: Vec3) {
    let Some(setup) = state.gravity.setup.clone() else { return };
    let (parts, offset) = joints::assembly_frame(state, &engine.reflection, root, |s, p| part_point(s, &setup, p));
    let before = frame::affine_of(state.dom.raw_get(root, setup.cframe));
    let turn = if target.matrix3 == before.matrix3 { Quat::IDENTITY } else {
        Quat::from_mat3a(&target.matrix3) * Quat::from_mat3a(&before.matrix3).inverse()
    };
    // The turn is a rotation. Quat::from_mat3a takes the frames as orthonormal; when the stored frame has drifted off that,
    // its quaternion is off unit length and the write maps every part's frame by I + |turn|²(R - I) on each received pose. A spinning
    // ball owned by a loopback client grew its axes to 1e6 studs over about a hundred frames that way, and its world box asked
    // the spatial grid for 4e9 cells (loopback-ownership/character-hits-balls under L4-HUMANOID's 2-tick pairs). A turn within
    // 1e-4 of unit length is kept as it is, so an ordinary received pose writes the same bits as before.
    let turn = if (turn.length_squared() - 1.0).abs() > 1e-4 { turn.normalize() } else { turn };
    let offset = from_root(state, &setup, root, offset);
    let centre = Vec3::from(before.translation) + offset;
    let moved = Vec3::from(target.translation - before.translation) + (turn * offset - offset);
    publish(state, &engine.reflection, &engine.hooks.borrow(), &setup, &parts, root,
        Motion { linear, omega, moved, single_pose: None, turn, centre: (turn != Quat::IDENTITY || omega != Vec3::ZERO).then_some(centre) });
    if let Some(scene) = &mut state.physics { scene.motion_changed(root); }
}

/// A simulation step: an anchored assembly that moves (an anchored root a script gave a velocity, as a conveyor) keeps its root's
/// motion in each of its parts' bodies, as a client's step does (Studio 0.747, a playing client and its server: a part welded to an
/// anchored part moving at 1 stud/s and split off in the next frame reads the motion, with no read in between, where one split off in
/// the frame of the weld reads none; tools/parity/probes/assembly_reads.luau). Nothing is left for a later read to work out (a client's
/// first read of such a part in the frame costs what an anchored still one's does).
fn hold_anchored(state: &mut State, reflection: &Reflection, setup: &Setup) {
    let mut roots: Vec<InstanceId> = state
        .gravity
        .bodies
        .keys()
        .copied()
        .filter(|&part| state.dom.get(part).is_some() && state.dom.boolean(part, setup.anchored) == Some(true) && in_workspace(state, reflection, setup, part))
        .collect();
    roots.sort_unstable();
    for root in roots {
        let parts = joints::assembly_parts(state, reflection, root);
        if parts.len() > 1 && parts[0] == root {
            hold(state, setup, root, &parts[1..]);
        }
    }
}

/// One simulation step of a free assembly (`part` one of `component`'s): the velocity and spin it has (a first step reads the
/// ones a script set), plus the impulses since the last step, then four steps of 1/240 s on its first frame and one of 1/60 s
/// after (each: velocity, then the move by it), the spin turning it about its centre of mass as a free rigid body.
#[allow(clippy::too_many_arguments)]
fn fly(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup, component: &[InstanceId], part: InstanceId, g: Vec3, dt: f32) {
    let input = take_motion::<false>(state, setup, component, part);
    let turning = input.spin != Vec3::ZERO || input.twist != Vec3::ZERO;
    let body = (input.push != Vec3::ZERO || turning).then(|| {
        if component.len() == 1 { return body_of(state, setup, component); }
        let assembly = joints::assembly_parts(state, reflection, part);
        body_of(state, setup, &assembly)
    });
    let (motion, _, _) = free_flight(input, body, g, dt);
    publish(state, reflection, hooks, setup, component, part, motion);
}

/// The flight and the two velocities after applying pending impulses, before integrating gravity.
fn free_flight(input: Input, body: Option<Body>, g: Vec3, dt: f32) -> (Motion, Vec3, Vec3) {
    let steps = if input.first { 4 } else { 1 };
    let mut ticks = std::iter::repeat_n(dt / steps as f32, steps);
    flight_steps::<false>(input, body, (|_, _| g, |_, _, _| None), None, &mut FlightDrift::default(), None, |_, _, _, _| ticks.next().map(|dt| (dt, 0.0)))
}

/// The rotation of a single free part that isn't turning, `ticks` physics steps on ([`frame::settled`]); true once it no longer changes.
pub(super) fn settle_rotation(state: &mut State, setup: &Setup, part: InstanceId, ticks: usize) -> bool {
    state.quiet_write = true;
    let settled = state.dom.settle_rotation(part, setup.cframe, ticks);
    state.quiet_write = false;
    settled
}

/// BasePart's mass and impulses: Mass, AssemblyMass, AssemblyCenterOfMass and GetMass() read the masses above; ApplyImpulse,
/// ApplyImpulseAtPosition and ApplyAngularImpulse act at an unanchored part's next physics step (read back after it), as measured.
fn install_body(engine: &Rc<Engine>, setup: &Rc<Setup>) {
    let reflection = &engine.reflection;
    let Some(base_part) = reflection.class_id("BasePart") else { return };
    let name = |text: &str| reflection.name_id(text);
    let mut behaviors = engine.behaviors.borrow_mut();
    let number = |value: f32| Ok(LuaValue::Number(value as f64));
    if let Some(mass) = name("Mass") {
        let setup = setup.clone();
        behaviors.add_getter(base_part, mass, crate::services::getter(move |_, engine, id| number(own_mass(&mut engine.state.borrow_mut(), &engine.reflection, &setup, id))));
    }
    if let Some(get_mass) = name("GetMass") {
        let setup = setup.clone();
        behaviors.add_method(base_part, get_mass, crate::services::method(move |_, engine, id, _| {
            Ok(crate::lua::values([LuaValue::Number(own_mass(&mut engine.state.borrow_mut(), &engine.reflection, &setup, id) as f64)]))
        }));
    }
    // CenterOfMass: the part's own mass centre in its local frame, in studs (its float32 order is unverified: see
    // `part_body`); before this the reflection default for the class's default size was returned
    if let Some(own_centre) = name("CenterOfMass") {
        behaviors.add_getter(base_part, own_centre, crate::services::getter(move |lua, engine, id| {
            let (centre, _, _) = part_local_point(&engine.state.borrow(), id);
            Ok(crate::lua::convert::to_lua(lua, engine, &frame::vector_value(centre))?)
        }));
    }
    // (the assembly's mass and centre, kept with its component while its parts stay where they are: joints::assembly_body)
    let assembly = |engine: &Rc<Engine>, setup: &Setup, id: InstanceId, centre: bool| {
        let mut state = engine.state.borrow_mut();
        let (mass, centre) = joints::assembly_body(&mut state, &engine.reflection, id, centre, |state, part| part_point(state, setup, part));
        Body { mass, centre, inertia: Mat3::ZERO }
    };
    if let Some(assembly_mass) = name("AssemblyMass") {
        let setup = setup.clone();
        behaviors.add_getter(base_part, assembly_mass, crate::services::getter(move |_, engine, id| number(assembly(engine, &setup, id, false).mass)));
    }
    if let Some(centre_of_mass) = name("AssemblyCenterOfMass") {
        let setup = setup.clone();
        behaviors.add_getter(base_part, centre_of_mass, crate::services::getter(move |lua, engine, id| {
            let centre = assembly(engine, &setup, id, true).centre;
            Ok(crate::lua::convert::to_lua(lua, engine, &frame::vector_value(centre))?)
        }));
    }
    // AngularAccelerationToTorque(acceleration, spin = 0) and TorqueToAngularAcceleration(torque, spin = 0): through the assembly's
    // inertia about its centre of mass, I a + w x (I w) and its inverse; an anchored assembly, or a part outside every world, answers
    // inf and 0 (Studio 0.747, a playing client and its server: a lone block, a welded pair turned, a Ball, a Massless part alone;
    // tools/parity/probes/part_methods.luau), the inertia added up the joints' tree (0.751: studio_assembly_centres.luau, 70
    // assemblies' torques to the bit)
    for (method_name, to_torque) in [("AngularAccelerationToTorque", true), ("TorqueToAngularAcceleration", false)] {
        let Some(method_id) = name(method_name) else { continue };
        let setup = setup.clone();
        behaviors.add_method(base_part, method_id, crate::services::method(move |lua, engine, id, args| {
            let given = super::parts::vector_argument(engine, args, 1)?;
            let spin = if args.get(2).is_nil() { Vec3::ZERO } else { super::parts::vector_argument(engine, args, 2)? };
            let inertia = {
                let mut state = engine.state.borrow_mut();
                let root = joints::root_part(&mut state, &engine.reflection, id);
                match root {
                    Some(root) if state.dom.boolean(root, setup.anchored) != Some(true) => {
                        let parts = joints::assembly_parts(&mut state, &engine.reflection, id);
                        let body = body_for_torque(&mut state, &engine.reflection, &setup, &parts, &mut TorqueParts::default());
                        // A welded partial record gives both methods the identity tensor, even on a
                        // Massless follower. A lone partial record still gives NaN before retirement.
                        let partial = parts.len() > 1 && (!body.inertia.is_finite() || parts[1..].iter().any(|&part| {
                            massless(&state, &setup, part) && !part_body::<true>(&state, &setup, part).1.is_finite()
                        }));
                        Some(if partial { Mat3::IDENTITY } else { body.inertia })
                    }
                    _ => None,
                }
            };
            let answer = match inertia {
                Some(inertia) if to_torque => inertia * given + spin.cross(inertia * spin),
                Some(inertia) => {
                    inverse_inertia(inertia) * (given - spin.cross(inertia * spin))
                }
                None if to_torque => Vec3::splat(f32::INFINITY),
                None => Vec3::ZERO,
            };
            Ok(crate::lua::values([crate::lua::convert::to_lua(lua, engine, &frame::vector_value(answer))?]))
        }));
    }
    // GetVelocityAtPosition(point): the assembly's velocity at the point, its root's velocity (the root's Velocity) and its spin across
    // the point's offset from the root, as a client keeps an assembly's motion (measured as above)
    if let Some(method_id) = name("GetVelocityAtPosition") {
        let setup = setup.clone();
        behaviors.add_method(base_part, method_id, crate::services::method(move |lua, engine, id, args| {
            let point = super::parts::vector_argument(engine, args, 1)?;
            let (answer, _) = motion_at(lua, engine, &setup, id, point)?;
            Ok(crate::lua::values([crate::lua::convert::to_lua(lua, engine, &frame::vector_value(answer))?]))
        }));
    }
    let vector = |args: &crate::lua::Args, index: usize| frame::vector_of(&crate::lua::convert::from_lua(args.get(index)));
    for (method, kind) in [("ApplyImpulse", 0u8), ("ApplyAngularImpulse", 1), ("ApplyImpulseAtPosition", 2)] {
        let Some(method_name) = name(method) else { continue };
        let setup = setup.clone();
        behaviors.add_method(base_part, method_name, crate::services::method(move |_, engine, id, args| {
            let Some(impulse) = vector(args, 1) else { return crate::lua::raise("Argument 1 missing or nil") };
            let at = if kind == 2 {
                let Some(at) = vector(args, 2) else { return crate::lua::raise("Argument 2 missing or nil") };
                Some(at)
            } else {
                None
            };
            let centre = at.map(|_| {
                if !engine.options.physics { return assembly(engine, &setup, id, true).centre; }
                // The impulse uses the centre of the physical body at its published poses.
                let mut state = engine.state.borrow_mut();
                let parts = joints::assembly_parts(&mut state, &engine.reflection, id);
                let root = parts[0];
                let points = parts.iter().map(|&part| {
                    let (at, mass, massless) = part_point(&state, &setup, part);
                    (at, if part != root && massless { 0.0 } else { mass })
                });
                let origin = part_point(&state, &setup, root).0;
                origin + joints::mass_centre(&state, points).1
            });
            let mut state = engine.state.borrow_mut();
            if let Some(pending) = pending_impulse(&mut state, &engine.reflection, &setup, id) {
                match (kind, at, centre) {
                    (0, ..) => pending.linear += impulse,
                    (1, ..) => pending.angular += impulse,
                    (_, Some(at), Some(centre)) => {
                        pending.linear += impulse;
                        pending.angular += (at - centre).cross(impulse);
                    }
                    _ => {}
                }
            }
            Ok(crate::lua::none())
        }));
    }
}

fn pending_impulse<'a>(state: &'a mut State, reflection: &Reflection, setup: &Setup, part: InstanceId) -> Option<&'a mut PendingImpulse> {
    if state.dom.boolean(part, setup.anchored) != Some(false) { return None; }
    // A visual excluded from the solver still transmits an impulse to its mobile carrier.
    let target = if state.physics.as_ref().is_some_and(|scene| scene.untracked_visual(&state.dom, part)) {
        let root = joints::grid_root(state, reflection, part);
        if state.dom.boolean(root, setup.anchored) == Some(true) { return None; }
        root
    } else { part };
    if let Some(physics) = &mut state.physics { physics.motion_changed(target); }
    Some(state.gravity.impulses.get_or_default(target))
}

pub(super) fn blast_impulse(state: &mut State, reflection: &Reflection, setup: &Setup, part: InstanceId, linear: Vec3, angular: Vec3) {
    if let Some(pending) = pending_impulse(state, reflection, setup, part) {
        pending.linear += linear;
        pending.blast_angular += angular;
    }
}
