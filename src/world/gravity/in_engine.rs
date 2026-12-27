//! What the crate `engine` has of `world::gravity`, which itself is in `motion`

use super::*;
use glam::Mat3;
use glam::Quat;
use glam::Vec3;
use mlua::prelude::*;
use rbx_dom_weak::types::Variant;
use crate::world::physics::collide::Pose;

/// The places Player:RequestStreamAroundAsync has the server stream around for `player` now ([`request_focus`])
#[doc(hidden)]
pub fn requested_foci(state: &State, player: InstanceId) -> impl Iterator<Item = Vec3> + '_ {
    let now = state.sched.heartbeat_count;
    state.gravity.requested.iter().filter(move |&&(owner, _, until)| owner == player && until > now).map(|&(_, at, _)| at)
}

/// Server replication uses the same additional focus parts as client simulation.
#[doc(hidden)]
pub fn added_foci(state: &State, player: InstanceId) -> impl Iterator<Item = InstanceId> + '_ {
    state.gravity.added.iter().filter_map(move |&(owner, part)| (owner == player).then_some(part))
}

/// Whether a part is Massless: it weighs nothing in its assembly unless it is the root (its own, alone), and outside every world it
/// weighs what it would ([`own_mass`]).
#[doc(hidden)]
pub fn massless(state: &State, setup: &Setup, part: InstanceId) -> bool {
    setup.massless.is_some_and(|name| state.dom.boolean(part, name) == Some(true))
}

/// A part's own mass centre, mass and Massless flag before any joint or world transform.
#[doc(hidden)]
pub fn part_local_point(state: &State, part: InstanceId) -> joints::Point {
    let setup = state.gravity.setup.as_ref().expect("installed gravity");
    let (mass, _, centre) = part_body::<false>(state, setup, part);
    (centre, mass, massless(state, setup, part))
}

#[doc(hidden)]
pub fn physical_properties(state: &State, setup: &Setup, part: InstanceId) -> [f32; 6] {
    let read = |value: Option<&Value>| match value {
        Some(Value::Dom(variant)) => match &**variant {
            Variant::PhysicalProperties(rbx_dom_weak::types::PhysicalProperties::Custom(custom)) => Some(*custom),
            _ => None,
        },
        // (a script's PhysicalProperties.new(...) is kept as it was given)
        Some(Value::Lua(value)) => match &**value {
            LuaValue::UserData(data) => data
                .borrow::<lune_roblox::datatypes::types::PhysicalProperties>()
                .ok()
                .map(|properties| rbx_dom_weak::types::CustomPhysicalProperties::from(*properties)),
            _ => None,
        },
        _ => None,
    };
    // A part's own CustomPhysicalProperties, else its MaterialVariant's.
    let custom = setup.custom_physical.and_then(|name| read(state.dom.raw_get(part, name)))
        .or_else(|| setup.variant.and_then(|names| read(crate::derived::material_variant_properties(&state.dom, &names, part))));
    if let Some(custom) = custom {
        return [custom.density(), custom.friction(), custom.elasticity(), custom.friction_weight(), custom.elasticity_weight(), custom.acoustic_absorption()];
    }
    let item = setup.material.and_then(|name| state.dom.raw_get(part, name)).and_then(Value::as_enum);
    item.and_then(|id| setup.materials.get(&id).copied()).unwrap_or(crate::derived::MATERIAL_PHYSICAL_PROPERTIES[0].1)
}

/// A part's mass, Massless or not ([`massless`] says when it counts), its inertia tensor about its centre of mass and that centre,
/// in its own frame: a box's from its Size, a sphere's for a Ball, a cylinder's (along X) for a Cylinder, each about the part's
/// position; a wedge's and a corner wedge's own, half and a third of the box's volume, about their own centres (world/convex.rs
/// mass_properties: measured, Studio 0.747, client and server). A primitive counts each axis as at least [`MASS_MIN_SIZE`].
#[doc(hidden)]
pub fn part_body<const SCALED_INERTIA: bool>(state: &State, setup: &Setup, part: InstanceId) -> (f32, Mat3, Vec3) {
    let size = match setup.size.and_then(|name| state.dom.raw_get(part, name)) {
        Some(Value::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
        _ => Vec3::ONE,
    };
    let density = physical_properties(state, setup, part)[0];
    let class = state.dom.at(part).class;
    if let Some(properties) = crate::meshes_collision::mass(state, part, size, density) {
        return properties;
    }
    let size = size.max(Vec3::splat(MASS_MIN_SIZE));
    let shape = setup.shape.and_then(|name| state.dom.raw_get(part, name)).and_then(|value| match value {
        Value::EnumItem(item) => Some(*item),
        _ => None,
    });
    let boxed = Vec3::new(size.y * size.y + size.z * size.z, size.x * size.x + size.z * size.z, size.x * size.x + size.y * size.y) / 12.0;
    let volume = size.x * size.y * size.z;
    // (a wedge's or corner wedge's own inertia and centre, per unit of its volume)
    let own = |kind: super::super::convex::Kind, mass: f32| {
        let (exact, centre, inertia) = super::super::convex::mass_properties(kind, (size * 0.5).max(Vec3::ZERO));
        let scale = if exact > 0.0 { f64::from(mass) / exact } else { 0.0 };
        let tensor = if SCALED_INERTIA { scaled_tensor(kind, size) * density } else { super::super::convex::inertia_matrix(&inertia, scale) };
        (mass, tensor, centre.as_vec3())
    };
    // The float32 order of a ball's and a corner wedge's mass and a wedge's centre: a ball d³·(π/6)·ρ, a corner wedge
    // (x·y·z·f32(1/3))·ρ, a wedge's centre (0, −y·f32(1/6), z·f32(1/6)). Unverified: it was fitted to Studio 0.749 simulator
    // probes from before 2026-12-17, which are not an allowed source.
    let (volume, moments, dimensions, unit) = if shape.is_some() && shape == setup.ball {
        let r = size.min_element() * 0.5;
        let d = size.min_element();
        let volume = (d * d * d) * (std::f32::consts::PI / 6.0);
        (volume, Vec3::splat(0.4 * r * r), Vec3::splat(2.0 * r),
            Vec3::splat((std::f32::consts::PI / 6.0) * 0.1))
    } else if shape.is_some() && shape == setup.cylinder {
        let (r, h) = (size.y.min(size.z) * 0.5, size.x);
        let across = (3.0 * r * r + h * h) / 12.0;
        let unit_mass = std::f32::consts::FRAC_PI_4;
        let unit_across = unit_mass * 1.75 / 12.0;
        // (as every shape's: its box's volume times the unit shape's; shape_torques.luau tells it from pi r r h)
        (h * (2.0 * r) * (2.0 * r) * unit_mass, Vec3::new(0.5 * r * r, across, across), Vec3::new(h, 2.0 * r, 2.0 * r),
            Vec3::new(unit_mass * 0.125, unit_across, unit_across))
    } else if (shape.is_some() && shape == setup.wedge_shape) || (shape.is_none() && Some(class) == setup.wedge_part) {
        let (mass, inertia, centre) = own(super::super::convex::Kind::Wedge, (volume * 0.5) * density);
        let sixth = 1.0f32 / 6.0;
        return (mass, inertia, Vec3::new(centre.x, -(size.y * sixth), size.z * sixth));
    } else if (shape.is_some() && shape == setup.corner_shape) || (shape.is_none() && Some(class) == setup.corner_part) {
        let mass = (volume * (1.0 / 3.0)) * density;
        return own(super::super::convex::Kind::CornerWedge, mass);
    } else {
        (volume, boxed, size, Vec3::splat(1.0 / 6.0))
    };
    let mass = volume * density;
    let diagonal = if SCALED_INERTIA { scaled_inertia(unit, dimensions) * density } else { moments * mass };
    (mass, Mat3::from_diagonal(diagonal), Vec3::ZERO)
}

/// [`scaled_inertia`] of a shape whose axes are not its principal ones: the unit shape's products of inertia scale as its second
/// moments do (Studio 0.751, client and server: every torque of tools/parity/probes/shape_torques.luau's wedges and corner wedges, of
/// six sizes and three turns, to the bit).
fn scaled_tensor(kind: super::super::convex::Kind, size: Vec3) -> Mat3 {
    let (.., unit) = super::super::convex::mass_properties(kind, Vec3::splat(0.5));
    let unit = super::super::convex::inertia_matrix(&unit, 1.0);
    let moments = scaled_inertia(Vec3::new(unit.x_axis.x, unit.y_axis.y, unit.z_axis.z), size);
    let volume = size.x * size.y * size.z;
    let (xy, xz, yz) = (unit.x_axis.y * size.x * size.y * volume, unit.x_axis.z * size.x * size.z * volume, unit.y_axis.z * size.y * size.z * volume);
    Mat3::from_cols(Vec3::new(moments.x, xy, xz), Vec3::new(xy, moments.y, yz), Vec3::new(xz, yz, moments.z))
}

/// Motion at a point on a fixed assembly, relative to its authored root position.
#[doc(hidden)]
pub fn anchored_point_velocity(state: &State, root: InstanceId, point: Vec3) -> (Vec3, Vec3) {
    let Some(&(linear, spin)) = state.gravity.bodies.get(&root) else { return (Vec3::ZERO, Vec3::ZERO) };
    if spin == Vec3::ZERO { return (linear, spin); }
    let setup = state.gravity.setup.as_ref().expect("installed gravity");
    let origin = Vec3::from(frame::affine_of(state.dom.raw_get(root, setup.cframe)).translation);
    (linear + spin.cross(point - origin), spin)
}

/// Sets `part`'s body ([`Gravity::bodies`]).
#[doc(hidden)]
pub fn set_body(state: &mut State, part: InstanceId, velocity: Vec3, spin: Vec3) {
    if velocity == Vec3::ZERO && spin == Vec3::ZERO {
        state.gravity.bodies.remove(&part);
    } else {
        state.gravity.bodies.insert(part, (velocity, spin));
    }
}

/// Each of `parts` (of `root`'s assembly) keeps in its body the motion the root's body gives it, the velocity at its own position and
/// the spin ([`hold_path`]); they are worked out ([`Gravity::stale`]), the root with them.
#[doc(hidden)]
pub fn hold(state: &mut State, setup: &Setup, root: InstanceId, parts: &[InstanceId]) {
    let (at_root, spin) = state.gravity.bodies.get(&root).copied().unwrap_or((Vec3::ZERO, Vec3::ZERO));
    let position = |state: &State, part: InstanceId| Vec3::from(frame::affine_of(state.dom.raw_get(part, setup.cframe)).translation);
    let root_at = position(state, root);
    state.gravity.stale.remove(&root);
    for &part in parts {
        let own = at_root + spin.cross(position(state, part) - root_at);
        set_body(state, part, own, spin);
        if state.gravity.bodies.contains_key(&part) {
            state.gravity.moving.insert(part, ());
        }
        state.gravity.stale.remove(&part);
    }
    state.joints.motion = !state.gravity.moving.is_empty();
}

#[doc(hidden)]
pub fn take_motion<const RIGID: bool>(state: &mut State, setup: &Setup, component: &[InstanceId], part: InstanceId) -> Input {
    let flight = state.gravity.flight.get(&part).copied();
    let read = |state: &State, name: Option<NameId>| name.and_then(|name| state.dom.raw_get(part, name)).and_then(frame::vector_of);
    let (linear, spin) = flight.unwrap_or_else(|| {
        // A spinning corner wedge can have a stationary centre of mass and a moving part origin.
        // A legacy place can also supply only the origin velocity, leaving the assembly field at its class default.
        let linear = read(state, setup.assembly_linear).filter(|v| *v != Vec3::ZERO
            || RIGID && setup.assembly_linear.is_some_and(|name| state.dom.at(part).stored(name).is_some()))
            .or_else(|| read(state, Some(setup.velocity))).unwrap_or(Vec3::ZERO);
        let spin = read(state, setup.assembly_angular).filter(|v| *v != Vec3::ZERO).or_else(|| read(state, setup.rot_velocity)).unwrap_or(Vec3::ZERO);
        (linear, spin)
    });
    let mut impulses = PendingImpulse::default();
    for other in component {
        if let Some(pending) = state.gravity.impulses.remove(other) {
            impulses.linear += pending.linear;
            impulses.angular += pending.angular;
            impulses.blast_angular += pending.blast_angular;
        }
    }
    Input { linear, spin, push: impulses.linear, twist: impulses.angular, blast_twist: impulses.blast_angular, first: flight.is_none(), steering: false }
}

/// How the quiet writes of one finish_frame are told to the property hooks,
/// worked out at the first: whether any hook has a use for a part's motion.
#[derive(Default)]
#[doc(hidden)]
pub struct Publication {
    dispatch: Option<Dispatch>,
}

impl Publication {
    #[doc(hidden)]
    pub fn publish(&mut self, state: &mut State, reflection: &Reflection, hooks: &Hooks,
        setup: &Setup, assembly: (InstanceId, &[InstanceId]), motion: Motion, poses: Option<(Pose, &[Pose])>) {
        publish_motion::<false>(state, reflection, hooks, setup, assembly, motion, Some(self), poses);
    }

    fn dispatch(&mut self, state: &State, hooks: &Hooks, setup: &Setup, mode: crate::MotionHooks) -> Dispatch {
        use crate::MotionHooks;
        static DENSE: std::sync::OnceLock<MotionHooks> = std::sync::OnceLock::new();
        let dispatch = *self.dispatch.get_or_insert_with(|| {
            let switch = crate::env_track::cached(crate::env_track::Key::R_ENGINE_DENSE_MOTION, &DENSE, |v| match v {
                Some("0") => MotionHooks::All,
                Some("check") => MotionHooks::Check,
                _ => MotionHooks::Filtered,
            });
            let (Some(al), Some(aa), Some(rv)) = (setup.assembly_linear, setup.assembly_angular, setup.rot_velocity)
                else { return Dispatch::Ordered };
            if mode == MotionHooks::All || switch == MotionHooks::All
                || !hooks.motion_is_unobserved(state, [setup.cframe, setup.velocity, al, aa, rv]) {
                return Dispatch::Ordered;
            }
            if mode == MotionHooks::Check || switch == MotionHooks::Check { Dispatch::Check } else { Dispatch::Quiet }
        });
        debug_assert!(dispatch == Dispatch::Ordered || state.physics.is_none() && state.quiet_write && state.gravity.is_stepping());
        dispatch
    }
}

#[doc(hidden)]
pub fn publish(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup,
    component: &[InstanceId], part: InstanceId, motion: Motion) {
    publish_motion::<false>(state, reflection, hooks, setup, (part, component), motion, None, None);
}

#[doc(hidden)]
pub fn publish_invalid_rotation(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup,
    root: InstanceId, motion: Motion) {
    publish_motion::<true>(state, reflection, hooks, setup, (root, std::slice::from_ref(&root)), motion, None, None);
}

fn publish_motion<const INVALID_ROTATION: bool>(state: &mut State, reflection: &Reflection, hooks: &Hooks, setup: &Setup,
    (part, component): (InstanceId, &[InstanceId]), motion: Motion, publication: Option<&mut Publication>, poses: Option<(Pose, &[Pose])>) {
    let Motion { mut linear, mut omega, moved, single_pose, turn, centre } = motion;
    if INVALID_ROTATION { linear = Vec3::NAN; omega = Vec3::NAN; }
    // (a step that moves the assembly leaves its parts for a client to work out again at their next placed read: placed_read)
    let moves = INVALID_ROTATION || moved != Vec3::ZERO || turn != Quat::IDENTITY;
    state.gravity.stepping = true;
    state.quiet_write = true;
    // simulate owns the scene through writeback. Without its installed
    // Humanoid controller (including simple flight), keep ordinary dispatch.
    // The local mode cannot escape this call, even on an early exit.
    use crate::MotionHooks;
    static MODE: std::sync::OnceLock<MotionHooks> = std::sync::OnceLock::new();
    let mode = if state.physics.is_none() && state.humanoids.control.is_some() {
        crate::env_track::cached(crate::env_track::Key::R_ENGINE_MOTION_HOOKS, &MODE, |value| match value {
            Some("0") => MotionHooks::All,
            Some("check") => MotionHooks::Check,
            _ => MotionHooks::Filtered,
        })
    } else { MotionHooks::All };
    let dispatch = publication.map_or(Dispatch::Ordered, |p| p.dispatch(state, hooks, setup, mode));
    let observed = dispatch != Dispatch::Quiet;
    let hook_cf = observed && hooks.has_active_property_hooks(state, setup.cframe);
    let hook_vel = observed && hooks.has_active_property_hooks(state, setup.velocity);
    let hook_al = observed && setup.assembly_linear.is_some_and(|name| hooks.has_active_property_hooks(state, name));
    let hook_aa = observed && setup.assembly_angular.is_some_and(|name| hooks.has_active_property_hooks(state, name));
    let hook_rv = observed && setup.rot_velocity.is_some_and(|name| hooks.has_active_property_hooks(state, name));
    let any_hooks = hook_cf || hook_vel || hook_al || hook_aa || hook_rv;
    let has_joints = state.joints.has_components();
    let placing_joints = has_joints && state.joints.is_placing();
    let mut cframe_changed_count = 0u32;
    let mut first_cframe_changed = part;
    let mut frame_spare = state.gravity.frame_spare.take();
    static SLOTS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let cache = crate::env_track::cached(crate::env_track::Key::R_ENGINE_MOTION_SLOTS, &SLOTS, |value| value != Some("0"));
    let mut previous_unit = None;
    let delta = centre.filter(|_| cache && component.len() > 1).map(|c| crate::dom::assembly_turn(c, moved, turn));
    let mut remaining = component;
    if dispatch == Dispatch::Quiet && !placing_joints && moves && single_pose.is_none() && poses.is_none()
        && let (Some(transform), Some(c), Some(al), Some(aa), Some(rv)) =
            (&delta, centre, setup.assembly_linear, setup.assembly_angular, setup.rot_velocity)
    {
        let names = [setup.cframe, setup.velocity, al, aa, rv];
        // Scratch space for a batch of parts. Larger assemblies continue
        // in order, and any unconverted suffix uses the general writer.
        let mut results = [(0, Vec3::ZERO); 16];
        while !remaining.is_empty() {
            let count = state.dom.write_assembly(remaining, names, transform, (c, moved), (linear, omega), &mut results);
            let (done, rest) = remaining.split_at(count);
            for (&other, &(mask, velocity)) in done.iter().zip(&results) {
                if mask & crate::dom::MOTION_CFRAME != 0 {
                    if cframe_changed_count == 0 { first_cframe_changed = other; }
                    cframe_changed_count += 1;
                    super::super::broadphase::part_moved(state, other, setup.cframe, &mut previous_unit);
                }
                record_motion(state, other, velocity, linear, omega, true, true);
            }
            remaining = rest;
            if count < results.len() { break; }
        }
    }
    for (index, &other) in remaining.iter().enumerate() {
        // Rigid translation preserves each part's offset from the centre.
        // Accumulating the same displacement at different world positions
        // can otherwise gradually change the length of the weld.
        let placement = poses.map(|(body, parts)| {
            let local = parts[index];
            let basis = (turn != Quat::IDENTITY).then(|| body.rot * local.rot);
            (body.pos + body.rot * local.pos, basis)
        });
        let (mask, velocity) = state.dom.write_part_motion::<INVALID_ROTATION>(
            other,
            setup.cframe,
            setup.velocity,
            setup.assembly_linear,
            setup.assembly_angular,
            setup.rot_velocity,
            moved,
            placement.or(single_pose),
            turn,
            centre,
            linear,
            omega,
            &mut frame_spare,
            delta.as_ref(),
        );
        if mask & crate::dom::MOTION_CFRAME != 0 {
            if cframe_changed_count == 0 {
                first_cframe_changed = other;
            }
            cframe_changed_count += 1;
            if cache && !any_hooks && !placing_joints {
                super::super::broadphase::part_moved(state, other, setup.cframe, &mut previous_unit);
            } else {
                super::super::broadphase::stored(state, reflection, other, setup.cframe);
            }
            if placing_joints {
                joints::stored(state, other, setup.cframe, None);
            }
        }
        if any_hooks && mask != 0 {
            if hook_cf && mask & crate::dom::MOTION_CFRAME != 0 {
                hooks.publish_property(state, other, setup.cframe, mode);
            }
            if hook_vel && mask & crate::dom::MOTION_VELOCITY != 0 {
                hooks.publish_property(state, other, setup.velocity, mode);
            }
            if hook_al && mask & crate::dom::MOTION_ASSEMBLY_LINEAR != 0 && let Some(name) = setup.assembly_linear {
                hooks.publish_property(state, other, name, mode);
            }
            if hook_aa && mask & crate::dom::MOTION_ASSEMBLY_ANGULAR != 0 && let Some(name) = setup.assembly_angular {
                hooks.publish_property(state, other, name, mode);
            }
            if hook_rv && mask & crate::dom::MOTION_ROT_VELOCITY != 0 && let Some(name) = setup.rot_velocity {
                hooks.publish_property(state, other, name, mode);
            }
        }
        record_motion(state, other, velocity, linear, omega, cache, moves);
    }
    state.gravity.frame_spare = frame_spare;
    state.joints.motion = true;
    state.quiet_write = false;
    state.gravity.stepping = false;
    // (the centres of mass read since the last step, worked out again where the step left the parts)
    if has_joints {
        joints::published_assembly(state, part, first_cframe_changed, cframe_changed_count);
    }
}

#[inline]
fn record_motion(state: &mut State, other: InstanceId, velocity: Vec3, linear: Vec3, omega: Vec3, cache: bool, moves: bool) {
    if cache && moves && state.gravity.repeat_move(other, velocity, linear, omega) { return; }
    state.gravity.record_flight(other, linear, omega);
    set_body(state, other, velocity, omega);
    state.gravity.moving.insert(other, ());
    if moves {
        state.gravity.stale.insert(other, STALE_STEP);
    } else if !state.gravity.stale.is_empty() {
        state.gravity.stale.remove(&other);
    }
}
