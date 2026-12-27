//! What the crate `motion` has of `world::physics`, which itself is in `engine`

use super::*;
use crate::world::physics::body::Collider;
use crate::world::physics::body::in_engine::BodiesInEngine as _;
use crate::world::physics::body::in_engine::MeshFloorInEngine as _;
use crate::world::physics::collide::Pose;
use crate::world::physics::collide::Shape;
use crate::world::physics::contact::Material;
use crate::world::physics::in_kinds::FlightShapeInKinds as _;
use crate::world::physics::in_physics::PhysicsInPhysics as _;
use crate::world::physics::in_services::PhysicsInServices as _;
use crate::world::physics::skateboard::in_engine::BoardInEngine as _;
use crate::world::physics::terrain::in_motion::GroundInMotion as _;
use crate::world::physics::terrain::in_motion::PhysicsInMotion as _;
use crate::world::physics::terrain::in_world::GroundInWorld as _;
use glam::Mat3;
use glam::Quat;
use glam::Vec3;
use std::rc::Rc;
use std::time::Instant;
use super::super::gravity::Input;
use super::super::gravity::Motion;

// A motion write needs a fresh first observation. Other changes can
// invalidate the connections and geometry used throughout a frame.
#[derive(PartialEq)]
/// What changed in the scene since the last frame. `Poses`: only rigs' own parts moved against their bodies (an animation's
/// Motor6D.Transform), which a walker's frame path reads afresh.
pub(crate) enum SceneEdits { None, Poses, Motion, Sleep, Other }

/// [`warn_place_solver`] again for a loopback run's server, which mounted its place before its output reached the run's.
#[doc(hidden)]
pub fn warn_linked_place_solver(server: &Engine) {
    if server.state.borrow().physics.as_ref().is_some_and(|scene| scene.other_solver) { server.warn(PLACE_SOLVER_WARNING); }
}

pub(crate) fn install(engine: &Rc<Engine>, sensor: Option<Rc<super::super::part_sensor::Names>>) {
    let r = &engine.reflection;
    let (Some(shape), Some(world_root), Some(part), Some(terrain)) = (query::ShapeNames::resolve(r), r.class_id("WorldRoot"), r.class_id("BasePart"), r.class_id("Terrain")) else { return };
    let (Some(anchored), Some(collidable), Some(group), Some(gravity)) = (r.name_id("Anchored"), r.name_id("CanCollide"), r.name_id("CollisionGroupId"), r.name_id("Gravity")) else { return };
    let (Some(touch), Some(query)) = (r.name_id("CanTouch"), r.name_id("CanQuery")) else { return };
    let participation = Participation { terrain, anchored, collide: collidable, touch, query };
    let fixed = r.name_id("PhysicsSteppingMethod").zip(r.enum_item("PhysicsSteppingMethod", "Fixed"));
    let requested = crate::env_track::var(crate::env_track::Key::R_ENGINE_PHYSICS_BIRTH_TICKS).and_then(|v| birth_ticks(&v));
    let phase = crate::env_track::var(crate::env_track::Key::R_ENGINE_PHYSICS_WORLD_PHASE).and_then(|v| v.parse::<u8>().ok()).filter(|&p| p < 4);
    let clock = rows::FineClock::new(phase, requested);
    if !engine.options.edit_mode() {
        engine.state.borrow_mut().sched.set_initial_game_time(f64::from(clock.origin) / 240.0);
    }
    engine.state.borrow_mut().physics = Some(Box::new(Physics {
        names: Names { shape, world_root, part, participation, group, gravity, fixed, fluid: aero_names::Fluid::resolve(r), spring: r.class_id("SpringConstraint"),
            pivots: ["HingeConstraint", "BallSocketConstraint", "UniversalConstraint"].map(|name| r.class_id(name)),
            prismatic: r.class_id("PrismaticConstraint"),
            torsion: r.class_id("TorsionSpringConstraint"), humanoid: r.class_id("Humanoid"),
            align_position: r.class_id("AlignPosition").zip(r.name_id("Responsiveness")), skateboard: skateboard::Names::resolve(r),
            linear_velocity: r.class_id("LinearVelocity") }, dirty: true, masks_changed: false, written_groups: 0, exclusions_changed: true,
        pending: Parts::default(), handed: Parts::default(), candidates: Parts::default(), conveyors: Parts::default(), reanchored: Parts::default(), roots: Parts::default(), retiring: Vec::new(), departing: Vec::new(), reserved: Vec::new(), next: Vec::new(), pieces: body::Pieces::default(), members: Vec::new(),
        flights: humanoid::walk::flight::Flights::new(),
        placed: Vec::new(),
        hierarchy_scratch: Vec::new(), reframed: Vec::new(), driven_bodies: Vec::new(), prepared: 0, awake_parts: 0, gravity: 196.2, clock,
        bodies: Bodies::default(), aero: Vec::new(), broad: Broad::default(), samples: Default::default(), sleep: Sleep::default(), sleep_changed: true,
        islands: Islands::default(), contacts: Contacts::default(), events: events::Events::new(r),
        summaries: summaries::Summaries::default(),
        solver: Solver::default(),
        sources: rows::Sources::default(), foci: Vec::new(), spheres: Vec::new(),
        fallen: fallen::FallenParts::new(r),
        mass_parts: Vec::new(), timings: crate::env_track::var_os(crate::env_track::Key::R_ENGINE_PHYSICS_TIMING).filter(|v| v == "1").map(|_| Vec::with_capacity(1024)),
        legacy_welded_mass: crate::env_track::var_os(crate::env_track::Key::R_ENGINE_LEGACY_WELDED_MASS).is_none_or(|v| v != "0"), other_solver: false, controllers: None, winches: None, terrain: terrain::Ground::new(r),
    }));

    engine.state.borrow_mut().joints.physics_links = Some(Vec::new());
    let mut hooks = engine.hooks.borrow_mut();
    let parts: Vec<_> = r.classes.iter().map(|class| class.is_a(part) && !class.is_a(terrain)).collect();
    let parts = Rc::new(parts);
    let hier = parts.clone();
    let roots: Vec<_> = r.classes.iter().map(|class| class.is_a(world_root)).collect();
    let exclusion = r.class_id("NoCollisionConstraint");
    if let Some(class) = exclusion { engine.state.borrow_mut().dom.count_of_class(class); }
    hooks.hierarchy_changed.push(Box::new(move |state, id, old, new| {
        let Some(workspace) = state.collection.departures.workspace() else { return };
        let Some(scene) = &mut state.physics else { return };
        let in_workspace = |parent| parent == workspace || state.dom.home(parent) == Some(workspace) && state.dom.get(parent).is_some_and(|obj| !roots[obj.class as usize]);
        let (was, is) = (old.is_some_and(in_workspace), new.is_some_and(in_workspace));
        if was && !is && !scene.fallen.stepped.is_empty() {
            scene.hierarchy_scratch.push(id);
            while let Some(node) = scene.hierarchy_scratch.pop() {
                if scene.fallen.stepped.remove(&node) {
                    let rate = scene.bodies.find(node).and_then(|id| scene.bodies.meta[id].rate_change);
                    scene.fallen.departed.insert(node, rate);
                }
                if let Some(obj) = state.dom.get(node) { obj.children.copy_to(&mut scene.hierarchy_scratch); }
            }
        }
        if scene.dirty { return; }
        if !was && !is { return; }
        scene.hierarchy_scratch.push(id);
        while let Some(node) = scene.hierarchy_scratch.pop() {
            let Some(obj) = state.dom.get(node) else { continue };
            if roots[obj.class as usize] { continue; }
            if exclusion == Some(obj.class) || hier[obj.class as usize] && exclusion.is_some_and(|class| state.dom.tracked_count(class) != 0) {
                scene.exclusions_changed = true;
            }
            if hier[obj.class as usize] {
                scene.bodies.endpoints.mark(node);
                scene.bodies.endpoints.mark_root(node);
                if scene.bodies.find(node).is_some() {
                    scene.pending.add(node);
                } else if state.dom.home(node) == Some(workspace) {
                    if participation.enabled(&state.dom, node) { scene.pending.add(node); }
                    else if state.dom.boolean(node, anchored) != Some(true) { scene.candidates.add(node); }
                }
            }
            obj.children.copy_to(&mut scene.hierarchy_scratch);
        }
    }));
    let properties: Vec<_> = ["CFrame", "Name", "Size", "Shape", "Anchored", "CanCollide", "CanTouch", "CanQuery", "Massless", "Material", "CustomPhysicalProperties",
        "CollisionGroup", "CollisionGroupId", "RootPriority"].into_iter()
        .chain(crate::derived::material_variant_physics().then_some("MaterialVariant")).filter_map(|s| r.name_id(s)).collect();
    let name = r.name_id("Name");
    let size = r.name_id("Size");
    let group_name = r.name_id("CollisionGroup");
    hooks.add_property_hook_for(&properties, Box::new(move |state, id, key| {
        let Some(scene) = &mut state.physics else { return };
        if key == anchored || key == scene.names.shape.cframe {
            scene.bodies.endpoints.mark(id);
            scene.bodies.endpoints.mark_root(id);
        }
        let Some(body) = scene.bodies.find(id) else {
            if ![anchored, collidable, touch, query].contains(&key) || !parts[state.dom.at(id).class as usize] { return; }
            let Some(workspace) = state.collection.departures.workspace() else { return };
            if state.dom.home(id) == Some(workspace) {
                if key == anchored && !scene.dirty { scene.reanchored.add(id); }
                if participation.enabled(&state.dom, id) {
                    scene.pending.add(id);
                } else if key == anchored {
                    scene.candidates.add(id);
                }
            }
            return;
        };
        if (key == touch || key == query) && participation.enabled(&state.dom, id) { return; }
        if key == anchored { scene.reanchored.add(id); }
        if Some(key) == group_name {
            scene.events.group_changed(id);
        } else {
            scene.events.property_written(id, key == scene.names.shape.cframe || Some(key) == size);
        }
        let resized_asleep = Some(key) == size && scene.sleep.sleeping(body);
        scene.bodies.meta[body].resized_asleep = resized_asleep;
        if key == scene.names.shape.cframe && scene.bodies.meta[body].valid && super::super::frame::affine_of(state.dom.raw_get(id, key)).is_finite() {
            scene.note_pose(body);
            let m = &mut scene.bodies.meta[body];
            if !m.first && !m.anchored && !m.constrained && m.root == id && m.clock().starting(scene.clock.next).is_none() {
                m.rate_change = rows::RateChange::aligned_start(scene.clock.next, m.rate_change);
            }
        } else if Some(key) != name || scene.bodies.meta[body].parts.len() > 1 {
            scene.pending.add(id);
        }
    }));
    if let Some(can_touch) = r.name_id("CanTouch") {
        let owner = Rc::downgrade(engine);
        hooks.add_property_hook_for(&[can_touch], Box::new(move |state, id, _| {
            if let Some(engine) = owner.upgrade() {
                let _ = events::sync_interest(&engine, state, id, events::InterestChange::CanTouch);
            }
        }));
    }
    if let Some(exclusion) = exclusion {
        let keys: Vec<_> = ["Part0", "Part1", "Enabled"].into_iter().filter_map(|name| r.name_id(name)).collect();
        hooks.add_property_hook_for(&keys, Box::new(move |state, id, _| {
            if state.dom.at(id).class == exclusion && let Some(scene) = &mut state.physics { scene.exclusions_changed = true; }
        }));
    }
    let velocity: Vec<_> = ["Velocity", "RotVelocity", "AssemblyLinearVelocity", "AssemblyAngularVelocity"].into_iter().filter_map(|s| r.name_id(s)).collect();
    hooks.add_property_hook_for(&velocity, Box::new(|state, id, _| {
        if let Some(scene) = &mut state.physics && let Some(body) = scene.bodies.find(id) {
            scene.bodies.drive_samples.discard(body);
            let asleep = scene.sleep.sleeping(body);
            scene.refresh_motion(body);
            let m = &mut scene.bodies.meta[body];
            if !m.first && !m.anchored && (asleep || m.clock().starting(scene.clock.next).is_none()) {
                m.rate_change = rows::RateChange::aligned_start(scene.clock.next, m.rate_change);
            }
        }
    }));
    hooks.add_property_hook_for(&[gravity], Box::new(|state, world, _| {
        if let Some(scene) = &mut state.physics {
            scene.sleep_changed |= scene.sleep.gravity_changed(&mut scene.bodies, world, scene.clock.next, &mut scene.events);
        }
    }));
    hooks.instance_freed.push(Box::new(move |state, id| {
        if let Some(scene) = &mut state.physics {
            scene.events.freed(&state.dom, id);
            scene.summaries.freed(id);
            scene.fallen.stepped.remove(&id);
            scene.fallen.departed.remove(&id);
            if exclusion == Some(state.dom.at(id).class) { scene.exclusions_changed = true; }
            scene.bodies.endpoints.mark(id);
            scene.bodies.endpoints.mark_root(id);
            if scene.bodies.find(id).is_some() { scene.pending.add(id); }
        }
    }));
    drop(hooks);
    events::install(engine);
    events::install_touching_parts(engine);
    movers::install(engine);
    if let Some(sensor) = sensor { controllers::install(engine, sensor); }
    if let (Some(workspace), Some(count)) = (r.class_id("Workspace"), r.name_id("GetNumAwakeParts")) {
        engine.behaviors.borrow_mut().add_method(workspace, count, crate::services::method(|_, engine, _, _| {
            // Studio 0.747 sleep-writes: a write wakes a part at the simulation step, never inside the write itself.
            let n = engine.state.borrow().physics.as_ref().map_or(0, |scene| scene.awake_parts);
            Ok(crate::lua::values([mlua::Value::Number(n as f64)]))
        }));
    }
    constraints::install(engine);
}

/// What scripts read of physics where it is off: the parts a part touches, and no awake count, which nothing keeps
/// (Workspace:GetNumAwakeParts answers 0 and reports itself, like the Humanoid states physics decides: world/humanoid.rs).
pub(crate) fn install_without_physics(engine: &Rc<Engine>) {
    events::install_touching_parts(engine);
    let r = &engine.reflection;
    if let (Some(workspace), Some(count)) = (r.class_id("Workspace"), r.name_id("GetNumAwakeParts")) {
        engine.behaviors.borrow_mut().add_method(workspace, count, crate::services::method(|lua, engine, _, _| {
            engine.missing(lua, "Workspace", "GetNumAwakeParts (the count physics keeps)")?;
            Ok(crate::lua::values([mlua::Value::Number(0.0)]))
        }));
    }
}

/// Anchored MeshParts enter physics as one conservative placeholder box collider and lazily
/// decode/expand into their exact convex hulls on first broadphase overlap before narrowphase.
/// `R_ENGINE_PHYSICS_LAZY_MESH_COLLIDERS=0` eagerly builds all anchored convex hulls at assembly.
fn lazy_mesh_colliders_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_PHYSICS_LAZY_MESH_COLLIDERS, &ON, |value| value != Some("0"))
}

pub(crate) fn group_index(state: &State, part: InstanceId, name: NameId) -> Option<usize> {
    let group = state.dom.number(part, name).unwrap_or(0.0);
    (0.0..f64::from(u32::BITS)).contains(&group).then_some(group as usize)
}

pub(crate) fn collision_filter(state: &State, part: InstanceId, name: NameId, masks: &[u32]) -> (u32, u32) {
    group_index(state, part, name).map_or((0, u32::MAX), |g| (1 << g, masks[g]))
}

fn rim(shape: &query::Shape, half: Vec3) -> f32 {
    match shape {
        query::Shape::Ball(r) => *r,
        query::Shape::Cylinder(height, radius) => height.hypot(*radius),
        _ => half.length(),
    }
}

/// An anchored assembly is `first` only through the frame it was made in: the frame end clears it as it clears an awake
/// body's above. An anchored part is never prepared, so it used to stay `first` for good. Unanchoring builds a new
/// assembly, which is `first` again. `R_ENGINE_ANCHORED_FIRST_FRAME=0` keeps an anchored assembly `first` for good.
fn anchored_first_frame() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_ANCHORED_FIRST_FRAME, &ON, |value| value != Some("0"))
}

#[doc(hidden)]
pub fn angular_stride(m: &mut body::Assembly, spin2: f32, torsion: bool, first: usize) -> usize {
    let rim2 = spin2 * (m.radius * m.radius);
    if torsion && m.radius <= m.min_edge {
        // The compact axis-and-defaults cube stayed coarse at 70 rad/s, then ran fine
        // for fifteen frames after reaching 226 rad/s. A fast reversal inside that
        // period did not reclassify it. The next coarse interval kept its original phase.
        let fast = rim2 > (90.0 * (m.min_edge + 0.6)).powi(2);
        if fast && m.rate_change.is_none_or(|change| change.tick < first) {
            m.rate_change = Some(rows::RateChange::hold_fine(first, m.rate_change));
        }
        return 4;
    }
    // A rotating 0.5 x 1 x 4 paddle ran at 120 or 240 Hz. A 0.2-stud-thick wedge
    // under constant torque ran at 240 Hz on all 29 post-birth intervals.
    if rim2 > (30.0 * m.min_edge).powi(2) { 1 }
    else if rim2 > (15.0 * m.min_edge).powi(2) { 2 }
    else { 4 }
}

#[doc(hidden)]
pub fn birth_ticks(raw: &str) -> Option<u8> { raw.parse::<u8>().ok().filter(|&n| n <= 7) }

// The rate arbiter compares the integrated pose with the displacement
// implied by the outgoing velocity. Rotation is measured as XYZ angles,
// not the rotation vector. A unit cube tripped the finer rate between
// 94.38 and 94.39 rad/s about Y, near 189 about X and Z, and near 120
// about (1,1,0). Even a free spinning cube can interrupt its own step.
fn promotes(turn: Quat, angular: Vec3, displacement: Vec3, correction: Vec3) -> bool {
    let distance = displacement.length();
    let linear = correction.length() / (solver::SLOP + distance);
    if distance > 0.000005 && linear > 0.6 { return true; }
    if turn == Quat::IDENTITY && angular == Vec3::ZERO { return false; }
    // At the XYZ singularity one unit in the sine changes the branch.
    // Round once after forming the relative basis.
    let rows = glam::DMat3::from_quat(turn.as_dquat().normalize()).as_mat3().transpose().to_cols_array_2d();
    let (x, y, z) = lune_roblox::datatypes::types::float32::to_euler("XYZ", &rows);
    let euler = Vec3::new(x, y, z);
    let angle = euler.length();
    angle + distance > 0.000005 && linear + (euler - angular).length() / (solver::SLOP + angle) > 0.6
}

// Swept bounds can overlap while the objects are still apart. Leave a
// roundoff allowance when evaluating touching shapes far from the origin.
fn separated_sphere(a: &Collider, b: &Collider) -> bool {
    let Shape::Ball { r } = a.shape else { return false };
    let distance = match b.shape {
        Shape::Ball { r: other } => (a.pose.pos - b.pose.pos).length() - other,
        Shape::Box { half } => collide::sphere::box_distance(a.pose.pos, &b.pose, half),
        _ => return false,
    };
    let scale = a.pose.pos.abs().max(b.pose.pos.abs()).max_element().max(r);
    distance > r + 4.0 * f32::EPSILON * scale
}

// The pool and bowling recordings leave the struck object motionless
// through a swept crossing, even if the last published poses overlap.
// A sleeping assembly rejoins on the coarse grid, without retroactively
// integrating gravity. Wait for the support and impact to solve together.
fn wake_start(b: &Bodies, pair: broad::Pair, tick: usize) -> bool {
    if !tick.is_multiple_of(4) { return false; }
    let (a, c) = (&b.shapes[pair.0], &b.shapes[pair.1]);
    !separated_sphere(a, c) && !separated_sphere(c, a)
}

// Upper boxes in the standing tower continue on the free-flight grid until the
// impact below them produces relative closing motion. A swept pair alone cannot
// load two separated or just-touching parallel faces falling with equal velocities.
fn unloaded_box_faces(bodies: &Bodies, a: &Collider, b: &Collider, down: Vec3) -> bool {
    if bodies.velocity.linear[a.body] != bodies.velocity.linear[b.body]
        || bodies.velocity.spin[a.body] != Vec3::ZERO || bodies.velocity.spin[b.body] != Vec3::ZERO { return false; }
    let (Shape::Box { half: ah }, Shape::Box { half: bh }) = (&a.shape, &b.shape) else { return false };
    let ad = (a.pose.rot.transpose() * down).abs();
    let bd = (b.pose.rot.transpose() * down).abs();
    if ad.max_element() < 1.0 - 1e-6 || bd.max_element() < 1.0 - 1e-6 { return false; }
    let height = (*ah).dot(ad) + (*bh).dot(bd);
    let distance = (a.pose.pos - b.pose.pos).dot(down).abs();
    let scale = a.pose.pos.dot(down).abs().max(b.pose.pos.dot(down).abs()).max(1.0);
    distance >= height - 2.0 * f32::EPSILON * scale
}

// Studio 0.747 loaded-winch: a loose 1.8-stud cube on the 5 × 0.6 × 5 moving pan
// left all three cables on the same coarse grid. The pan rocked up to 1.54 degrees.
// Check the cargo footprint and relative motion over the proposed 60 Hz interval.
#[doc(hidden)]
pub fn on_mobile_support(bodies: &Bodies, cargo: &Collider, base: &Collider, down: Vec3, gravity: Vec3) -> bool {
    let Shape::Box { half } = &base.shape else { return false };
    let to_base = base.pose.rot.transpose();
    let up = to_base * -down;
    let axis = up.abs().max_position();
    let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
    if half[axis] >= half[u].min(half[v]) || up[u].abs() * half[u] + up[v].abs() * half[v] >= up[axis].abs() * half[axis] {
        return false;
    }

    let (sweep_radius, extent) = match cargo.shape {
        Shape::Box { half } => {
            let r = to_base * cargo.pose.rot;
            (half.length(), r.x_axis.abs() * half.x + r.y_axis.abs() * half.y + r.z_axis.abs() * half.z)
        }
        Shape::Ball { r } => {
            // A mechanism owns its clock even before the first constraint
            // rows. A loose ball has the same footprint at every spin angle.
            if [cargo.body, base.body].into_iter().any(|i| bodies.meta[i].driven_rate.ceiling == Some(0)) { return false; }
            (0.0, Vec3::splat(r))
        }
        _ => return false,
    };
    let offset = to_base * (cargo.pose.pos - base.pose.pos);
    let margin_u = half[u] - offset[u].abs() - extent[u];
    let margin_v = half[v] - offset[v].abs() - extent[v];
    let gap = offset[axis] * up[axis].signum() - half[axis] - extent[axis];
    if margin_u <= 0.0 || margin_v <= 0.0 || gap < -solver::SLOP { return false; }

    let normal = base.pose.rot.col(axis) * up[axis].signum();
    let point = cargo.pose.pos - normal * extent[axis];
    let relative_speed = |at: Vec3| {
        let velocity = |id: body::BodyId| bodies.velocity.linear[id] + bodies.velocity.spin[id].cross(at - bodies.pos[id]);
        to_base * (velocity(cargo.body) - velocity(base.body))
    };
    let speed = relative_speed(point);
    let normal_speed = speed[axis] * up[axis].signum();
    let dt = 1.0 / 60.0;
    let spin = bodies.velocity.spin[cargo.body] - bodies.velocity.spin[base.body];
    let sweep = spin.length() * sweep_radius * dt;
    let mut reach = speed.abs() * dt + Vec3::splat(sweep);
    if matches!(cargo.shape, Shape::Ball { .. }) {
        // With no slip the contact point stands still but the centre rolls.
        // Other contacts can redirect a roll. Use the same bounding radius
        // as free flight, excluding twist about the support normal.
        if bodies.meta[cargo.body].single_pair && bodies.meta[base.body].single_pair {
            let end = (offset + relative_speed(cargo.pose.pos) * dt).abs() + extent;
            if end[u] >= half[u] || end[v] >= half[v] { return false; }
        } else {
            reach += Vec3::splat(spin.cross(normal).length() * extent.length() * dt);
        }
    }
    let fall = (-gravity.dot(normal)).max(0.0) * dt * dt;
    gap <= solver::SLOP + (-normal_speed).max(0.0) * dt + fall + sweep
        && normal_speed.abs() * dt + fall + sweep < 2.0 * half[axis].min(extent[axis])
        && reach[u] < margin_u && reach[v] < margin_v
}

fn static_contact_stride(moving: &Collider, wall: &Collider, velocity: Vec3, spin: Vec3, down: Vec3, gravity: Vec3, single: bool) -> usize {
    let Shape::Box { half: wall_half } = wall.shape else { return 1 };
    let to_wall = wall.pose.rot.transpose();
    let offset = to_wall * (moving.pose.pos - wall.pose.pos);
    let local_down = to_wall * down;
    let axis = local_down.abs().max_position();
    let flat = local_down[axis].abs() >= 1.0 - 1e-6;
    let h = 1.0 / 60.0;
    match moving.shape {
        Shape::Ball { r } if single => {
            let edge = offset.abs() + Vec3::splat(r);
            let centered = flat && (0..3).all(|i| i == axis || edge[i] <= wall_half[i]);
            if centered && spin == Vec3::ZERO && velocity.cross(down).length_squared() < 1e-10
                && (velocity + gravity * h).length() * h < 2.0 * r { 4 } else { 1 }
        }
        Shape::Box { half } => {
            let relative = to_wall * moving.pose.rot;
            let extent = relative.x_axis.abs() * half.x + relative.y_axis.abs() * half.y + relative.z_axis.abs() * half.z;
            let gap = offset.abs() - wall_half - extent;
            let rim_speed = spin.length() * half.length();
            let cut = box_speed_cut(half);
            let stride = if half.x == half.y && half.y == half.z {
                cube_stride(velocity, cut).min(box_stride(rim_speed, cut))
            } else { box_stride(velocity.length().max(rim_speed), cut) };
            // The .05-stud wall control at 30 and 120 studs/s sampled the approaching tile at 120 and 240 Hz.
            if gap.max_element() > 0.0 || stride == 1 { return stride; }
            // A glider on the approach keeps its physical interval until the next sample,
            // including the penetration accumulated during its preceding coarse fall.
            let dt = stride as f32 / 240.0;
            let approach = velocity.dot(down).max(0.0) * dt;
            if !flat || offset[axis] * local_down[axis] >= 0.0 || gap[axis] < -(solver::SLOP + approach) { return 1; }
            let mut vertical = (moving.pose.rot.transpose() * down).abs();
            let dominant = vertical.max_position();
            vertical[dominant] = 0.0;
            if vertical.dot(half) > solver::SLOP { return 1; }
            // In both domino takes the initial upward launch advanced in whole 1/60 s intervals.
            // At the table edge it is the footprint at the start of the
            // interval that counts (reciprocating-pusher, both PH27s).
            let edge = offset.abs() + extent;
            if (0..3).all(|i| i == axis || edge[i] <= wall_half[i]) { stride } else { 1 }
        }
        _ => 1,
    }
}

#[doc(hidden)]
pub fn step(engine: &Engine, delta: f64) -> bool {
    let start = engine.state.borrow().physics.as_ref().filter(|scene| scene.timings.is_some()).map(|scene| (Instant::now(), scene.clock.next));
    super::super::ownership::restore_velocities(&mut engine.state.borrow_mut(), &engine.reflection);
    events::reports::watch_copies(engine);
    events::refresh_limbs(engine);
    controllers::before_step(engine);
    constraints::reel(engine, delta);
    let (skipped, mut signals_pending) = simulate(engine, delta);
    humanoid::publish(engine);
    super::super::ownership::finish_step(engine);
    signals_pending |= events::reports::settle(engine);
    if let Some((start, first_fine_tick)) = start {
        let wall_ns = start.elapsed().as_nanos() as u64;
        let mut state = engine.state.borrow_mut();
        let frame = state.sched.frame;
        if let Some(scene) = state.physics.as_mut() && let Some(samples) = scene.timings.as_mut() {
            samples.push(StepTiming { frame, dt: delta, wall_ns, skipped, first_fine_tick, last_fine_tick: scene.clock.next });
        }
    }
    signals_pending
}

fn simulate(engine: &Engine, delta: f64) -> (bool, bool) {
    if !delta.is_finite() || delta <= 0.0 { return (true, false); }
    let mut state = engine.state.borrow_mut();
    let links = state.joints.physics_links.as_ref().is_some_and(|ends| !ends.is_empty());
    let Some(scene) = &state.physics else { return (true, false) };
    let pairs = humanoid::translation::whole_pairs(&state, scene.clock.next);
    let fixed = scene.clock.first_slots.is_none() && scene.clock.measured_birth.is_some() && scene.fixed(&state, engine.world().workspace);
    let ground = scene.terrain.changed(&state.terrain) || !scene.has_work() && scene.terrain.refiltered(engine, &state, scene.names.group);
    let scene = state.physics.as_mut().expect("installed physics state");
    let schedule = scene.clock.increment(delta, fixed, pairs);
    let topology = scene.dirty || !scene.candidates.items.is_empty() || !scene.reanchored.items.is_empty() || links;
    if !topology && !ground && !scene.has_work() { return (true, false); }
    let Some(setup) = state.gravity.setup.clone() else { return (true, false) };
    // Property hooks from the single write-back see no scene to dirty or wake.
    let mut scene = state.physics.take().expect("installed physics state");
    if topology { scene.collect_topology(engine, &mut state); }
    let skipped = !ground && !scene.has_work();
    if !skipped {
        // Sources::notify consumes the rest/wake notices before the first
        // emission and again before each staged tick. Any change to the
        // assembly itself still requires the ordinary step.
        let rest_notices = scene.sleep_changed && scene.bodies.changes.iter()
            .all(|change| matches!(change.kind, rows::BodyChangeKind::Slept | rows::BodyChangeKind::Woke));
        let steady_assemblies = !topology && !scene.masks_changed && scene.pending.items.is_empty()
            && scene.conveyors.items.is_empty() && (scene.bodies.changes.is_empty() || rest_notices) && !scene.sources.pending();
        let edits = if !steady_assemblies {
            SceneEdits::Other
        } else if !scene.reframed.is_empty() || scene.bodies.awake.iter().any(|&id| scene.bodies.meta[id].refresh) {
            if scene.sleep_changed { SceneEdits::Other }
            else if humanoid::walk::posed_rigs(&state, &scene.reframed) && !scene.bodies.awake.iter().any(|&id| scene.bodies.meta[id].refresh) {
                SceneEdits::Poses
            } else { SceneEdits::Motion }
        } else if scene.sleep_changed { SceneEdits::Sleep } else { SceneEdits::None };
        scene.placed.clear();
        if edits == SceneEdits::Motion && humanoid::walk::placed_scene() {
            // A part a script moved still holds the place it left: a walker whose region reaches either place stays off its frame
            // path this frame (a touch there ends, and a gather would still see it there).
            for &id in &scene.reframed {
                if humanoid::walk::rider_body(&state, id) { continue; }
                let shapes = &scene.bodies.shapes[scene.bodies.meta[id].shapes.clone()];
                if let Some(bounds) = shapes.iter().map(broad::Bounds::of_collider).reduce(broad::Bounds::join) { scene.placed.push(bounds); }
            }
        }
        scene.edits(engine, &mut state, &setup);
        scene.update_poses(engine, &mut state, &setup, schedule.first);
        if !scene.placed.is_empty() {
            // and the place it went to (a body that moves on from there is an obstacle as any moving body is)
            for &id in &scene.reframed {
                if !scene.bodies.live(id) || humanoid::walk::rider_body(&state, id) { continue; }
                let shapes = &scene.bodies.shapes[scene.bodies.meta[id].shapes.clone()];
                if let Some(bounds) = shapes.iter().map(broad::Bounds::of_collider).reduce(broad::Bounds::join) { scene.placed.push(bounds); }
            }
        }
        let edits = if scene.update_terrain(engine, &state, &setup) { SceneEdits::Other } else { edits };
        scene.resolve_endpoints(engine, &mut state);
        if schedule.count > 0 {
            if !scene.conveyors.items.is_empty() { scene.keep_conveyor_motion(engine, &mut state, &setup); }
            scene.advance(engine, &mut state, &setup, schedule, edits);
            scene.sources.after_frame(&state, &scene.bodies, &scene.broad, schedule);
            scene.sources.end_frame(&mut state);
        }
    }
    scene.reanchored.clear();
    let fallen = (!scene.fallen.parts.is_empty()).then(|| std::mem::take(&mut scene.fallen.parts));
    let spent = (!scene.events.spent.is_empty()).then(|| std::mem::take(&mut scene.events.spent));
    let signals_pending = std::mem::take(&mut scene.events.deferred_touches) || fallen.is_some();
    state.physics = Some(scene);
    if let Some(mut spent) = spent {
        for part in spent.drain(..) { let _ = events::sync_interest(engine, &mut state, part, events::InterestChange::Disconnect); }
        state.physics.as_mut().expect("installed physics state").events.spent = spent;
    }
    if let Some(mut fallen) = fallen {
        drop(state);
        fallen::remove_fallen(engine, &fallen);
        fallen.clear();
        engine.state.borrow_mut().physics.as_mut().expect("installed physics state").fallen.parts = fallen;
    }
    (skipped, signals_pending)
}

#[doc(hidden)]
pub fn set_test_clock(engine: &Engine, phase: Option<u8>, count: Option<u8>) {
    let clock = rows::FineClock::new(phase, count);
    let mut state = engine.state.borrow_mut();
    state.sched.set_initial_game_time(f64::from(clock.origin) / 240.0);
    state.physics.as_mut().unwrap().clock = clock;
}

/// Methods of `Physics` that need what only this crate and those above it have
pub(crate) trait PhysicsInMotion: ::core::marker::Sized {
    fn assemble(
        &mut self,
        engine: &Engine,
        state: &mut State,
        setup: &gravity::Setup,
        world: InstanceId,
        parts: &[InstanceId],
        reuse: Option<body::BodyId>,
    ) -> body::BodyId;
    fn edits(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup);
    fn update_masks(&mut self, engine: &Engine, state: &State);
    fn update_poses(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup, tick: usize);
    fn prepare(&mut self, state: &mut State, setup: &gravity::Setup, frame: Frame<'_>);
    fn gather(&mut self, state: &mut State, setup: &gravity::Setup, frame: Frame<'_>, updated: bool);
    fn mechanism_rates(&mut self, state: &State, frame: Frame<'_>);
    fn select_contact_rates(&mut self, frame: Frame<'_>);
    fn advance(
        &mut self,
        engine: &Engine,
        state: &mut State,
        setup: &gravity::Setup,
        schedule: rows::Schedule,
        edits: SceneEdits,
    );
    fn finish_frame(
        &mut self,
        engine: &Engine,
        state: &mut State,
        setup: &gravity::Setup,
        frame: Frame<'_>,
        emitted: bool,
    );
}

impl PhysicsInMotion for Physics {
    fn assemble(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup,
        world: InstanceId, parts: &[InstanceId], reuse: Option<body::BodyId>) -> body::BodyId {
        let root = parts[0];
        let welded_mass = self.legacy_welded_mass;
        let flags = self.names.participation;
        let anchored = state.dom.boolean(root, flags.anchored) == Some(true);
        self.members.clear();
        self.members.extend(parts.iter().copied().filter(|&part| flags.member(&state.dom, part, root, anchored)));
        let carries_visuals = !anchored && self.members.len() != parts.len();
        let assembly = parts;
        let parts = &self.members[..];
        let p = &mut self.pieces;
        p.clear();
        p.masses.extend(parts.iter().enumerate().map(|(i, &part)| gravity::local_mass(state, setup, i, part)));
        let rig = (!anchored && assembly.len() > 1 && humanoid::drives_root(state, root))
            .then(|| gravity::joint_body(state, &engine.reflection, setup, root, &mut gravity::TorqueParts::default()));
        let mut mass = if let Some(rig) = rig { rig.world } else if carries_visuals {
            // A joint-carried visual can still contribute to its carrier's mass and inertia.
            gravity::body_with_scratch(state, setup, assembly, &mut self.mass_parts, |i, part| gravity::local_mass(state, setup, i, part))
        } else {
            gravity::body_with_scratch(state, setup, parts, &mut self.mass_parts, |i, _| p.masses[i])
        };
        if rig.is_none() && welded_mass && !anchored && assembly.len() > 1
            && let Some(grouped) = joints::solver_mass(state, &engine.reflection, root, setup) {
            mass.mass = grouped;
        }
        let valid = Bodies::valid(&mass);
        let names = &self.names;
        let masks = crate::services::physics::contact_masks(engine, state, world);
        let mut radius = 0.0_f32;
        let mut flight_shape = FlightShape::Other;
        let mut box_bounds = (!anchored && !carries_visuals && parts.len() > 1)
            .then_some((Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)));
        let mut min_edge = f32::INFINITY;
        let mut aero_body = (!anchored && valid && names.fluid.active(state, world)).then(crate::world::aero::AeroBody::default);
        let mut defer_meshes = anchored && valid && lazy_mesh_colliders_enabled();
        let mut any_deferred_candidate = false;
        if defer_meshes {
            for &member in parts {
                let collidable = state.dom.boolean(member, flags.collide) != Some(false);
                let (can_touch, _) = self.events.flags(state, member);
                if !(collidable || can_touch) { continue; }
                let solid = query::solid_with(state, &engine.reflection, &names.shape, member);
                let frame_pos = Vec3::from(solid.frame.translation) - mass.centre;
                let frame_rot = Mat3::from(solid.frame.matrix3);
                if !(frame_pos.is_finite() && frame_rot.is_finite() && solid.half_extents().is_finite()) { continue; }
                if crate::meshes_collision::deferred_bounds(state, member, solid.half_extents() * 2.0).is_some() {
                    any_deferred_candidate = true;
                } else {
                    defer_meshes = false;
                    break;
                }
            }
            defer_meshes &= any_deferred_candidate;
        }
        let mut has_deferred = false;
        for (index, &member) in parts.iter().enumerate() {
            let solid = query::solid_with(state, &engine.reflection, &names.shape, member);
            if assembly.len() == 1 {
                flight_shape = FlightShape::from_part(solid.shape, || {
                    let inertia = gravity::in_engine::part_body::<true>(state, setup, member).1;
                    Vec3::new(inertia.x_axis.x, inertia.y_axis.y, inertia.z_axis.z)
                });
            }
            let edge = 2.0 * solid.half_extents().min_element();
            if edge > 0.0 { min_edge = min_edge.min(edge); }
            let frame = Pose { pos: Vec3::from(solid.frame.translation) - mass.centre, rot: Mat3::from(solid.frame.matrix3) };
            if let Some(aero) = &mut aero_body {
                let forces = names.fluid.part_enabled(state, member);
                match solid.shape {
                    query::Shape::Ball(r) => aero.add_ball(frame.pos, 2.0 * r, forces),
                    query::Shape::Box(half) | query::Shape::Truss(half) => aero.add_box(frame.pos, frame.rot, half, forces, 1.0),
                    // (not measured yet: a wedge, corner wedge or cylinder flies as its box with its own volume)
                    query::Shape::Wedge(half) => aero.add_box(frame.pos, frame.rot, half, forces, 0.5),
                    query::Shape::CornerWedge(half) => aero.add_box(frame.pos, frame.rot, half, forces, 1.0 / 3.0),
                    query::Shape::Cylinder(length, radius) => aero.add_box(frame.pos, frame.rot, Vec3::new(length, radius, radius), forces, std::f32::consts::FRAC_PI_4),
                }
            }
            if let Some((lo, hi)) = &mut box_bounds {
                if let query::Shape::Box(half) = solid.shape {
                    let (pos, extent) = if let Some(root) = p.poses.first() {
                        let local = root.rot.transpose();
                        let rot = local * frame.rot;
                        let bounds = rot.x_axis.abs() * half.x + rot.y_axis.abs() * half.y + rot.z_axis.abs() * half.z;
                        (local * (frame.pos - root.pos), bounds)
                    } else { (Vec3::ZERO, half) };
                    *lo = lo.min(pos - extent);
                    *hi = hi.max(pos + extent);
                } else { box_bounds = None; }
            }
            radius = radius.max(frame.pos.length() + rim(&solid.shape, solid.half_extents()));
            p.poses.push(frame);
            let start = p.colliders.len();
            let collidable = state.dom.boolean(member, flags.collide) != Some(false);
            let (can_touch, interested) = self.events.flags(state, member);
            if valid && frame.pos.is_finite() && frame.rot.is_finite() && solid.half_extents().is_finite()
                && (collidable || can_touch) {
                let (group, mask) = collision_filter(state, member, names.group, &masks);
                let material = Material::from_properties(gravity::physical_properties(state, setup, member));
                let entered = if can_touch { super::super::broadphase::entered_at(state, member) } else { 0 };
                if defer_meshes
                    && let Some((centre, half)) = crate::meshes_collision::deferred_bounds(state, member, solid.half_extents() * 2.0)
                {
                    radius = radius.max((frame.pos + frame.rot * centre).length() + half.length());
                    let pose = Pose { pos: mass.centre + frame.pos, rot: frame.rot };
                    p.colliders.push(Collider {
                        body: 0, part: member, serial: state.dom.at(member).serial, entered, part_index: index,
                        shape: Shape::Box { half }, local: Pose::IDENTITY, from_body: frame, pose, centre, half,
                        group, mask, material, floor_geometry: body::FloorGeometry::Collider,
                        collidable, can_touch, interested, deferred_mesh: true,
                    });
                    has_deferred = true;
                } else {
                    solver_colliders(state, &solid, |shape, local, centre, half| {
                        let at = frame.compose(local);
                        let extent = if let Shape::Ball { r } = &shape { *r } else { half.length() };
                        radius = radius.max((at.pos + at.rot * centre).length() + extent);
                        let pose = Pose { pos: mass.centre + at.pos, rot: at.rot };
                        p.colliders.push(Collider { body: 0, part: member, serial: state.dom.at(member).serial, entered, part_index: index, shape, local,
                            from_body: at, pose, centre, half, group, mask, material, floor_geometry: body::FloorGeometry::Collider,
                            collidable, can_touch, interested, deferred_mesh: false });
                    });
                }
                body::MeshFloor::bind(state, &solid, &mut p.colliders[start..]);
            }
            p.ranges.push(start..p.colliders.len());
        }
        let board = if !anchored && valid && assembly.len() == 1 && parts.len() == 1 { skateboard::Board::of(state, names.skateboard, root, p.poses[0].rot) } else { None };
        let b = &mut self.bodies;
        let fixed = anchored || super::super::ownership::remote(engine, state, root);
        let changed_members = reuse.is_some_and(|id| {
            let old = &b.meta[id];
            !old.constrained && !old.contact && old.support.is_none() && b.parts[old.parts.clone()] != *parts
        });
        let id = b.install(reuse, world, parts, mass, fixed.then_some(root), p);
        if let Some(rig) = rig {
            b.joint_frame(id, rig.axes, rig.centre, rig.inertia, gravity::inverse_inertia(rig.inertia));
        }
        if has_deferred {
            b.meta[id].has_deferred = true;
            b.deferred_count += 1;
        }
        b.meta[id].board = board;
        b.visual_count(id, assembly.len() - parts.len());
        if !anchored && mass.mass.is_nan() { self.fallen.invalid_mass.add(root); }
        // A body that changes hands was in the world all along: the side that takes it over steps it on the ordinary
        // grid from its first frame, with no newborn's fine start (Studio 0.749 ownership-handoff-auto at world phase 1:
        // the client's first owned frame is one frame of travel, the server's next frame holds that pose).
        let handed = reuse.is_some() && assembly.iter().any(|&part| self.handed.contains(part));
        let b = &mut self.bodies;
        if !fixed && !handed {
            let start = self.clock.frame_first;
            let m = &mut b.meta[id];
            if !m.first && assembly.iter().any(|&part| self.reanchored.contains(part)) {
                // Anchoring then releasing the root in the same edit still
                // discards its clock (events/awake-membership-writes).
                m.first = true;
                m.rate_change = None;
            }
            if let Some(previous) = self.fallen.departed.remove(&root) {
                m.rate_change = rows::RateChange::aligned_start(start, previous);
            } else if m.first && m.rate_change.is_none() {
                let prefix = rows::FineClock::birth_prefix(state.sched.game_time, start);
                m.rate_change = Some(rows::RateChange { tick: start + prefix, before: 1 });
            } else if changed_members && !m.first {
                // events/touch-weld-rebuild: the original moving root
                // restarts on its grid when a member detaches or rejoins.
                m.rate_change = rows::RateChange::aligned_start(start, m.rate_change);
            }
        }
        b.meta[id].radius = radius;
        b.meta[id].flight_shape = if let Some((lo, hi)) = box_bounds {
            FlightShape::WeldedBoxes { speed_cut: (hi - lo + Vec3::splat(0.6)) * 30.0, centre: (hi + lo) * 0.5 }
        } else { flight_shape };
        b.meta[id].min_edge = min_edge;
        if self.aero.len() <= id { self.aero.resize(id + 1, None); }
        self.aero[id] = aero_body.filter(|a| !a.is_empty()).map(|mut a| { a.finish(); Rc::new(a) });
        if fixed {
            let input = motion_input(gravity::take_motion::<true>(state, setup, parts, root));
            b.velocity.linear[id] = input.linear;
            b.velocity.spin[id] = input.spin;
            let followers = parts.strip_prefix(&[root]).unwrap_or(parts);
            if !followers.is_empty() && (input.linear != Vec3::ZERO || input.spin != Vec3::ZERO) { gravity::hold(state, setup, root, followers); }
        }
        id
    }

    fn edits(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup) {
        let initial = self.dirty;
        if initial {
            state.gravity.scanned = true;
            let r = &engine.reflection;
            self.hierarchy_scratch.extend(state.dom.at(engine.world().workspace).children.iter().rev());
            while let Some(id) = self.hierarchy_scratch.pop() {
                let obj = state.dom.at(id);
                let class = r.class(obj.class);
                if class.is_a(self.names.world_root) { continue; }
                self.hierarchy_scratch.extend(obj.children.iter().rev());
                if class.is_a(self.names.part) && self.names.participation.enters(state, r, id) {
                    self.pending.add(id);
                }
            }
        }
        if std::mem::take(&mut self.exclusions_changed) {
            self.broad.exclusions.rebuild(state, &engine.reflection, |part| {
                self.events.invalidate(part);
                if let Some(id) = self.bodies.find(part) {
                    self.contacts.invalidate(self.bodies.meta[id].shapes.clone());
                    if self.bodies.inv_mass[id] > 0.0 {
                        self.sleep_changed |= self.sleep.wake(&mut self.bodies, id, &mut self.events);
                    }
                }
            });
            self.contacts.finish_edits();
        }
        for (a, b) in self.broad.pivots.drain_changes() {
            self.events.pivot_changed(a, b);
            for part in [a, b] {
                if let Some(id) = self.bodies.find(part) && self.sleep.sleeping(id) {
                    self.sleep_changed |= self.sleep.wake(&mut self.bodies, id, &mut self.events);
                }
            }
        }
        if self.masks_changed { self.update_masks(engine, state); }
        if self.pending.items.is_empty() && !initial { return; }
        self.broad.sleeping_changed(&self.bodies, &mut self.sleep);
        self.reserved.resize(self.bodies.meta.len(), false);
        let mut i = 0;
        while i < self.pending.items.len() {
            let part = self.pending.items[i];
            i += 1;
            if let Some(id) = self.bodies.find(part) && !self.bodies.meta[id].changed {
                self.bodies.meta[id].changed = true;
                self.retiring.push(id);
                if self.bodies.inv_mass[id] > 0.0 { self.departing.extend_from_slice(&self.bodies.parts[self.bodies.meta[id].parts.clone()]); }
                for &member in &self.bodies.parts[self.bodies.meta[id].parts.clone()] { self.pending.add(member); }
            }
            let Some(obj) = state.dom.get(part) else { continue };
            if !engine.reflection.class(obj.class).is_a(self.names.part) { continue; }
            let world = engine.world().workspace;
            // Four Studio 0.747 world-roots takes kept every WorldModel piece fixed until it entered Workspace.
            if super::super::world_root_of(state, &engine.reflection, self.names.world_root, part) != Some(world) { continue; }
            let next = joints::assembly_parts(state, &engine.reflection, part);
            let root = next[0];
            if !self.roots.add(root) { continue; }
            let flags = self.names.participation;
            let anchored = state.dom.boolean(root, flags.anchored) == Some(true);
            let mut reuse = None;
            let mut has_member = false;
            for &member in next.iter() {
                let previous = self.bodies.find(member);
                let participates = flags.member(&state.dom, member, root, anchored);
                has_member |= participates;
                if participates || previous.is_some() { self.pending.add(member); }
                if let Some(id) = previous && self.bodies.meta[id].root == root { reuse = Some(id); }
            }
            if has_member {
                if let Some(id) = reuse {
                    self.reserved[id] = true;
                }
                self.next.push((world, next, reuse));
            }
        }
        self.broad.wake.clear();
        for i in 0..self.retiring.len() {
            let id = self.retiring[i];
            let meta = &self.bodies.meta[id];
            let members = &self.bodies.parts[meta.parts.clone()];
            self.events.woke(members);
            // Studio 0.747 events/removal-phase: the mover's invalid pose was published on
            // the preceding step. The incremental layout retires that lane before integration.
            if meta.invalid_rotation && state.dom.get(meta.root).is_some()
                && !super::super::frame::affine_of(state.dom.raw_get(meta.root, self.names.shape.cframe)).is_finite() {
                self.fallen.retire_invalid(engine, state, setup, &self.bodies, id);
            }
            if self.bodies.deferred_count != 0 && self.bodies.meta[id].has_deferred && self.broad.has_resting_overlap(&self.bodies, id) {
                let mut to_expand = vec![id];
                self.expand_deferred_bodies(&engine.reflection, state, &mut to_expand);
            }
            self.broad.wake_neighbours(&self.bodies, id);
            self.sleep_changed |= if self.bodies.meta[id].resized_asleep { self.sleep.recheck(&mut self.bodies, id, &mut self.events) }
                else { self.sleep.wake(&mut self.bodies, id, &mut self.events) };
        }
        for &id in &self.broad.wake {
            if self.sleep.sleeping(id) { self.sleep_changed |= self.sleep.wake(&mut self.bodies, id, &mut self.events); }
        }
        self.broad.sleeping_changed(&self.bodies, &mut self.sleep);
        for id in self.retiring.drain(..) {
            self.bodies.endpoints.mark_root(self.bodies.meta[id].root);
            let shapes = self.bodies.meta[id].shapes.clone();
            self.contacts.invalidate(shapes.clone());
            self.broad.remove(shapes);
            let reuse = self.reserved[id];
            if !reuse { self.bodies.notice(id, rows::BodyChangeKind::Removed); }
            self.bodies.meta[id].publish_awake(&mut self.awake_parts, 0);
            self.bodies.retire(id, reuse);
            self.reserved[id] = false;
        }
        self.reframed.retain(|&id| self.bodies.meta[id].valid);
        let mut next = std::mem::take(&mut self.next);
        for (world, parts, reuse) in next.drain(..) {
            let id = self.assemble(engine, state, setup, world, &parts, reuse);
            self.bodies.endpoints.mark_root(self.bodies.meta[id].root);
            self.bodies.notice(id, if reuse.is_some() { rows::BodyChangeKind::Changed } else { rows::BodyChangeKind::Added });
            if !initial {
                self.broad.fixed_body(&self.bodies, id);
                if self.bodies.deferred_count != 0 && self.bodies.meta[id].has_deferred && self.broad.has_resting_overlap(&self.bodies, id) {
                    let mut to_expand = vec![id];
                    self.expand_deferred_bodies(&engine.reflection, state, &mut to_expand);
                }
                self.broad.wake.clear();
                self.broad.wake_neighbours(&self.bodies, id);
                for &other in &self.broad.wake { self.sleep_changed |= self.sleep.wake(&mut self.bodies, other, &mut self.events); }
            }
        }
        self.next = next;
        for part in self.departing.drain(..) {
            if self.bodies.find(part).is_none_or(|id| self.bodies.inv_mass[id] == 0.0) { state.gravity.left_flight(part); }
        }
        self.pending.clear();
        self.handed.clear();
        self.roots.clear();
        self.contacts.finish_edits();
        self.sleep.reserve(self.bodies.meta.len());
        self.broad.reserve(self.bodies.shapes.len());
        if initial { self.broad.topology(&self.bodies); }
        self.dirty = false;
    }

    fn update_masks(&mut self, engine: &Engine, state: &State) {
        self.masks_changed = false;
        let written = std::mem::take(&mut self.written_groups);
        let masks = crate::services::physics::contact_masks(engine, state, engine.world().workspace);
        let b = &mut self.bodies;
        self.broad.wake.clear();
        for id in 0..b.meta.len() {
            if !b.meta[id].valid { continue; }
            let mut changed = false;
            for shape in &mut b.shapes[b.meta[id].shapes.clone()] {
                if state.dom.get(shape.part).is_none() { continue; }
                let filter = collision_filter(state, shape.part, self.names.group, &masks);
                if filter != (shape.group, shape.mask) { (shape.group, shape.mask) = filter; changed = true; }
            }
            if changed {
                self.contacts.invalidate(b.meta[id].shapes.clone());
                self.broad.wake_neighbours(b, id);
            }
            // In events/filter-sleep-participants, an identical write woke sleepers in
            // the named group. A bit change left an already awake body's quiet time intact.
            let asleep = self.sleep.sleeping(id);
            let named = asleep && written != 0 && b.parts[b.meta[id].parts.clone()].iter().any(|&part| {
                state.dom.get(part).is_some() && collision_filter(state, part, self.names.group, &masks).0 & written != 0
            });
            if (asleep || written == 0) && (changed || named) {
                self.sleep_changed |= self.sleep.wake(b, id, &mut self.events);
            }
        }
        for &id in &self.broad.wake {
            if written == 0 || self.sleep.sleeping(id) { self.sleep_changed |= self.sleep.wake(b, id, &mut self.events); }
        }
        self.contacts.finish_edits();
    }

    fn update_poses(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup, tick: usize) {
        self.bodies.waking.clear();
        if self.reframed.is_empty() { return; }
        if self.sleep_changed {
            self.broad.sleeping_changed(&self.bodies, &mut self.sleep);
            self.sleep_changed = false;
        }
        self.broad.wake.clear();
        let welded_mass = self.legacy_welded_mass;
        if self.bodies.deferred_count != 0 {
            let mut to_expand = Vec::new();
            for &id in &self.reframed {
                if self.bodies.meta[id].has_deferred && self.broad.has_resting_overlap(&self.bodies, id) {
                    to_expand.push(id);
                }
            }
            self.expand_deferred_bodies(&engine.reflection, state, &mut to_expand);
        }
        let b = &mut self.bodies;
        for &id in &self.reframed {
            b.endpoints.mark_root(b.meta[id].root);
            let first = self.broad.wake.len();
            let fixed = b.meta[id].shapes.start;
            let old = (b.inv_mass[id] == 0.0 && b.meta[id].shapes.len() == 1).then(|| b.shapes[fixed].pose);
            self.broad.wake_neighbours(b, id);
            self.sleep_changed |= self.sleep.wake(b, id, &mut self.events);
            let range = b.meta[id].parts.clone();
            let parts = &b.parts[range.clone()];
            let masses = &b.part_mass[range.clone()];
            let root = b.meta[id].root;
            let rig = (!b.meta[id].anchored && (parts.len() > 1 || b.meta[id].visual_parts != 0) && humanoid::drives_root(state, root))
                .then(|| gravity::joint_body(state, &engine.reflection, setup, root, &mut gravity::TorqueParts::default()));
            let mut body = if let Some(rig) = rig { rig.world } else if b.meta[id].visual_parts != 0 && !b.meta[id].anchored {
                let assembly = joints::assembly_parts(state, &engine.reflection, b.meta[id].root);
                gravity::body_with_scratch(state, setup, &assembly, &mut self.mass_parts, |i, part| gravity::local_mass(state, setup, i, part))
            } else {
                gravity::body_with_scratch(state, setup, parts, &mut self.mass_parts, |i, _| masses[i])
            };
            if rig.is_none() && welded_mass && !b.meta[id].anchored && (b.meta[id].visual_parts != 0 || parts.len() > 1)
                && let Some(grouped) = joints::solver_mass(state, &engine.reflection, b.meta[id].root, setup) {
                body.mass = grouped;
            }
            if !Bodies::valid(&body) {
                self.pending.add(parts[0]);
                self.broad.remove(b.meta[id].shapes.clone());
                self.contacts.invalidate(b.meta[id].shapes.clone());
                b.invalidate(id);
                continue;
            }
            if b.inv_mass[id] == 0.0 {
                let input = motion_input(gravity::take_motion::<true>(state, setup, parts, b.meta[id].root));
                b.velocity.linear[id] = input.linear;
                b.velocity.spin[id] = input.spin;
                let root = b.meta[id].root;
                let followers = parts.strip_prefix(&[root]).unwrap_or(parts);
                if !followers.is_empty() && (input.linear != Vec3::ZERO || input.spin != Vec3::ZERO) {
                    gravity::hold(state, setup, root, followers);
                }
            }
            b.set_frame(id, body);
            let mut radius = 0.0_f32;
            for index in range {
                let solid = query::solid_with(state, &engine.reflection, &self.names.shape, b.parts[index]);
                b.part_pose[index] = Pose { pos: Vec3::from(solid.frame.translation) - body.centre, rot: Mat3::from(solid.frame.matrix3) };
                radius = radius.max(b.part_pose[index].pos.length() + rim(&solid.shape, solid.half_extents()));
                for shape in &mut b.shapes[b.part_shapes[index].clone()] {
                    shape.from_body = b.part_pose[index].compose(shape.local);
                    let extent = if let Shape::Ball { r } = &shape.shape { *r } else { shape.half.length() };
                    radius = radius.max((shape.from_body.pos + shape.from_body.rot * shape.centre).length() + extent);
                }
            }
            b.meta[id].radius = radius;
            if let Some(rig) = rig {
                b.joint_frame(id, rig.axes, rig.centre, rig.inertia, gravity::inverse_inertia(rig.inertia));
            }
            b.place_shapes(id);
            if b.inv_mass[id] == 0.0 { self.broad.fixed_body(b, id); }
            if let Some(old) = old {
                let floor = &b.shapes[fixed];
                if old.rot != floor.pose.rot {
                    self.contacts.invalidate(b.meta[id].shapes.clone());
                } else if matches!(floor.shape, Shape::Box { .. }) && old.rot.y_axis == Vec3::Y {
                    // A sleeping rider starts against its previous support
                    // once, provided the new floor still shares a cell.
                    // At height 19 the boundary is 4.3 studs down. Raising
                    // the same scene to 21 moves it to 6.3 (Studio 0.751).
                    let cells = broad::Bounds::of(floor).cells();
                    for &rider in &self.broad.wake[first..] {
                        let m = &b.meta[rider];
                        if !m.level_support || m.shapes.len() != 1 || m.reframe { continue; }
                        let moving = m.shapes.start;
                        let shape = &b.shapes[moving];
                        if matches!(shape.shape, Shape::Box { .. }) && shape.pose.pos.y > old.pos.y
                            && cells.overlaps(broad::Bounds::of(shape).cells()) {
                            let pair = broad::Pair(fixed.min(moving), fixed.max(moving));
                            let cache = m.sleeping_face.as_deref().filter(|(p, _)| *p == pair).map(|(_, c)| *c).unwrap_or_default();
                            b.waking.push((pair, old, cache));
                        }
                    }
                }
            }
            self.broad.wake_neighbours(b, id);
        }
        b.waking.sort_unstable_by_key(|row| row.0);
        for &id in &self.broad.wake {
            self.sleep_changed |= self.sleep.wake_contact(b, id, &mut self.events, tick);
        }
        self.contacts.finish_edits();
        self.contacts.discard_reframed(b);
        for &id in &self.reframed { b.meta[id].reframe = false; }
        self.reframed.clear();
    }

    fn prepare(&mut self, state: &mut State, setup: &gravity::Setup, frame: Frame<'_>) {
        let Frame { workspace, gravity: g, stream, fixed, schedule, air, .. } = frame;
        let skateboards = self.names.skateboard;
        let welded_mass = self.legacy_welded_mass;
        let b = &mut self.bodies;
        for slot in self.prepared..b.awake.len() {
            let id = b.awake[slot];
            let m = &mut b.meta[id];
            m.prepared = true;
            m.sleeping_face = None;
            m.near = false;
            m.stride = 1;
            m.driven_rate.ceiling = None;
            m.driven_rate.coupled = false;
            m.driven_rate.slider = false;
            m.through = schedule.slice;
            m.contact = false;
            m.constrained = false;
            m.support = None;
            let parts = &b.parts[m.parts.clone()];
            m.held = m.world == workspace && !gravity::within_reach(state, setup, parts, m.root, stream, &self.foci, &mut self.spheres);
            if m.held { continue; }
            if let Some(board) = &mut m.board { board.read(state, skateboards, m.root); }
            let wrote = m.refresh;
            let mut input = if m.refresh {
                m.refresh = false;
                m.sleep_rim = 0.0;
                motion_input(gravity::take_motion::<true>(state, setup, parts, m.root))
            } else {
                Input { linear: b.velocity.linear[id], spin: b.velocity.spin[id], first: m.first, ..Input::default() }
            };
            input.steering = m.board.is_some_and(|board| board.steering());
            m.last_linear = input.linear;
            m.last_spin = input.spin;
            m.start = b.pos[id];
            m.start_rot = b.rot[id];
            let aero_body = air.and(self.aero.get(id).cloned().flatten());
            let turning = input.spin != Vec3::ZERO || input.twist != Vec3::ZERO || input.blast_twist != Vec3::ZERO;
            let shape = m.flight_shape;
            // Only the free-body predictor can carry uninterrupted angular
            // momentum. Contact and drive impulses use the coupled integrator.
            let isolated = !fixed && input.blast_twist == Vec3::ZERO && aero_body.is_none() && m.board.is_none()
                && !matches!(shape, FlightShape::Other)
                && !b.shapes[m.shapes.clone()].iter().any(|shape| shape.collidable);
            let scaled = (isolated && turning && parts.len() == 1)
                .then(|| gravity::in_engine::part_body::<true>(state, setup, m.root));
            let mut body = if input.blast_twist != Vec3::ZERO || isolated && turning && parts.len() > 1 {
                let assembly;
                let members = if m.visual_parts == 0 { parts } else {
                    assembly = joints::assembly_parts(state, frame.reflection, m.root);
                    &assembly
                };
                Some(gravity::body_for_blast(state, setup, members, &mut self.mass_parts))
            } else if input.spin != Vec3::ZERO || input.twist != Vec3::ZERO || input.push != Vec3::ZERO || aero_body.is_some() || input.steering {
                // Script reads use the stored part frames. Recompute the same world inertia for a thrown spinning assembly.
                if m.visual_parts != 0 {
                    Some(b.world_body(id))
                } else {
                    let masses = &b.part_mass[m.parts.clone()];
                    Some(gravity::body_with_scratch(state, setup, parts, &mut self.mass_parts, |i, _| scaled.unwrap_or(masses[i])))
                }
            } else { None };
            let board = b.meta[id].board.map(|board| (board, b.rot_mat[id], b.meta[id].mass));
            let mut flight_board = b.meta[id].board;
            let start_rotation = b.rot_mat[id];
            let steer = |turn: Quat, spin: Vec3, h: f32| flight_board.as_mut().and_then(|board| board.steer_in_flight(start_rotation, turn, spin, h));
            let m = &mut b.meta[id];
            if welded_mass && (m.visual_parts != 0 || parts.len() > 1) && let Some(body) = &mut body {
                body.mass = m.mass;
            }
            let flight = aero_body.as_deref().zip(air).zip(body).map(|((surface, air), body)| crate::world::aero::Flight {
                body: surface, air, start_rot: Mat3::from_quat(m.start_rot), start_centre: m.start, mass: body.mass, shield: !m.first });
            let single = if m.visual_parts == 0 && let [(mass, inertia, _)] = &b.part_mass[m.parts.clone()] {
                let isotropic = input.blast_twist == Vec3::ZERO && *inertia == Mat3::from_diagonal(Vec3::splat(inertia.x_axis.x));
                Some(gravity::SinglePartFlight {
                    centre: m.start, mass: *mass, isotropic_moment: isotropic.then(|| scaled.map_or(*inertia, |s| s.1).x_axis.x),
                    basis: (isotropic && turning && (isolated || g == Vec3::ZERO) && aero_body.is_none() && board.is_none())
                        .then(|| Mat3::from(crate::world::frame::affine_of(state.dom.raw_get(m.root, setup.cframe)).matrix3)),
                    principal: scaled.filter(|_| !isotropic).map(|(_, i, _)| {
                        (Vec3::new(i.x_axis.x, i.y_axis.y, i.z_axis.z), b.rot_mat[id] * b.part_pose[m.parts.start].rot)
                    }),
                    centred: b.part_pose[m.parts.start].pos == Vec3::ZERO,
                })
            } else { None };
            let velocity = input.linear + input.push * b.inv_mass[id];
            // A vertical box drop can acquire a small sideways reaction on
            // landing. Keep filtering the fall through subsequent rebounds.
            let straight = !turning && velocity.with_y(0.0) == Vec3::ZERO;
            let vertical = !fixed && aero_body.is_none() && m.parts.len() == 1 && m.shapes.len() == 1
                && b.shapes[m.shapes.start].collidable && match shape {
                    FlightShape::Ball { .. } => straight,
                    FlightShape::Block { .. } | FlightShape::Cube { .. } =>
                        g.y < 0.0 && (straight && velocity.y <= -1.0 && m.start_rot * Vec3::Y == Vec3::Y
                            || m.activity.vertical().is_some() && !wrote),
                    _ => false,
                };
            // Leaving a contact doesn't cancel the temporary increase in
            // step frequency. The hold expires on the same world grid.
            let rolling = matches!(shape, FlightShape::Ball { .. } | FlightShape::Cube { .. } | FlightShape::Block { .. }) && !fixed && !isolated && !wrote
                && m.driven_rate.continuing(schedule.first + schedule.slice);
            let mut free_rate = (vertical && matches!(shape, FlightShape::Ball { .. }) || rolling).then_some(m.driven_rate);
            if let Some(rate) = &mut free_rate { rate.ceiling = Some(4); }
            let adaptive = isolated || vertical || rolling || matches!(shape, FlightShape::Cube { .. })
                || !turning && matches!(shape, FlightShape::Block { .. });
            let stride_of = |velocity, spin| {
                if fixed { 1 }
                else if isolated || rolling { shape.stride(velocity, spin) }
                else if adaptive || (!turning && m.first) { shape.stride(velocity, Vec3::ZERO) }
                else { 4 }
            };
            let flight_stride = stride_of(velocity, input.spin);
            m.stride = flight_stride;
            let first = schedule.first + schedule.slice;
            let clock = rows::Clock::new(flight_stride, m.rate_change);
            if m.first {
                m.early_half_step = !fixed && flight_stride == 2 && clock.rate_change.is_some_and(|c| c.tick.saturating_sub(first) > 2);
            }
            let launch = m.early_half_step && clock.rate_change.is_some_and(|c| first < c.tick);
            // Gravity is sampled one physical start ahead in free flight. Keep the sample
            // across callbacks without starts (Studio 0.751, gravity-off-midflight).
            let sample_gravity = |turn: Quat, linear: Vec3| {
                let g = m.flight_gravity.replace(g).unwrap_or(g);
                match board {
                    Some((board, rotation, mass)) => {
                        let rotation = if turn == Quat::IDENTITY { rotation } else { Mat3::from_quat(turn) * rotation };
                        board.acceleration(rotation, g, linear, mass)
                    }
                    None => g,
                }
            };
            let clocked = !fixed && (adaptive || launch || turning && matches!(shape, FlightShape::Ball { .. }));
            if vertical {
                m.activity.fall(wrote);
            } else if clocked && g == Vec3::ZERO && single.is_some() && board.is_none() && aero_body.is_none() {
                let radius = if matches!(shape, FlightShape::Ball { .. }) { m.radius * 3.0_f32.sqrt() } else { m.radius };
                m.activity.coast(wrote, first, m.start, m.start_rot, radius);
            } else { m.activity.clear(); }
            let waits = self.flights.rides(id) && !wrote && !m.first && !clocked && single.is_none() && aero_body.is_none()
                && board.is_none() && m.visual_parts == 0 && parts.len() > 1;
            // Integrate an unpowered weld at its centre, in world coordinates.
            // Adding a frame's combined displacement loses intervening f32
            // roundoff at off-origin positions (events/touch-weld-rebuild).
            let origin = if !turning && !waits && !input.steering && single.is_none() && aero_body.is_none() {
                m.start
            } else { Vec3::ZERO };
            let waiting = body.filter(|_| waits).and_then(|body| {
                let count = schedule.count - schedule.slice;
                self.flights.wait((id, body), input, m.radius, clock.intervals(first, count), [frame.dt, count as f32 * FINE_DT], g)
            });
            let prediction = if let Some(waiting) = waiting {
                waiting
            } else if clocked {
                let mut tick = first;
                let end = schedule.first + schedule.count;
                // A change of stride can overlap a span started here, never a pose already
                // published by an earlier callback (Studio 0.751, gravity/shared-clock-sizes).
                let mut previous_end = first;
                if wrote { m.flight_width = flight_stride; }
                let mut last_solve = None;
                let mut previous_turn = Quat::IDENTITY;
                let mut previous_width = 0;
                let compact = matches!(shape, FlightShape::Cube { .. } | FlightShape::Ball { .. });
                let interpolate = isolated || compact && input.spin.length_squared() > 60.0 * 60.0;
                let mut drift = gravity::FlightDrift { start: origin, rotation: interpolate.then_some(Quat::IDENTITY), dt: 0.0 };
                gravity::flight_steps::<true>(input, body, (sample_gravity, steer), single, &mut drift, flight, |velocity, spin, position, turn| {
                    if let Some((at, width, before)) = last_solve.take() {
                        if let Some(history) = m.activity.vertical_mut() {
                            history.free.observe(at, width, before, velocity.y, position.y, g != Vec3::ZERO, false);
                        } else if let Some(rest) = m.activity.free_mut() {
                            rest.observe(at, width, position, (turn * m.start_rot).normalize());
                        }
                    }
                    if m.activity.free().is_some_and(|h| h.ready.is_some()) { return None; }
                    if compact && previous_width > 1 && spin.length_squared() > 60.0 * 60.0
                        && promotes(turn * previous_turn.conjugate(), spin * (previous_width as f32 / 240.0), Vec3::ZERO, Vec3::ZERO) {
                        m.spin_until = tick.saturating_add(60);
                    }
                    let stride = stride_of(velocity, spin);
                    let clock = rows::Clock { stride, ..clock };
                    while tick < end {
                        let at = tick;
                        tick += 1;
                        let half = launch || !m.first && stride == 2;
                        let width = if let Some(rate) = &mut free_rate {
                            let stride = rate.select(clock, at, m.first && at == first, stride, 4);
                            rate.clock(rows::Clock { stride, ..clock }).starting(at)
                        } else if at < m.spin_until { Some(1) }
                        else { clock.flight_start(at, half, m.flight_width) };
                        let Some(width) = width else { continue };
                        previous_turn = turn;
                        previous_width = width;
                        if single.is_some() { self.samples.record(slot, at, width, position, turn * m.start_rot); }
                        if vertical || m.activity.free().is_some() { last_solve = Some((at, width, velocity.y)); }
                        let overlap = previous_end.saturating_sub(at);
                        m.flight_width = width;
                        previous_end = at + width;
                        return Some((width as f32 / 240.0, overlap as f32 / 240.0));
                    }
                    None
                })
            } else {
                let mut ticks = (first..schedule.first + schedule.count).filter_map(|at| clock.starting(at).map(|width| (at, width)));
                let mut drift = gravity::FlightDrift { start: origin, ..Default::default() };
                gravity::flight_steps::<true>(input, body, (sample_gravity, steer), single, &mut drift, flight,
                    |_, _, position, turn| ticks.next().map(|(at, width)| {
                        if single.is_some() { self.samples.record(slot, at, width, position, turn * m.start_rot); }
                        (width as f32 / 240.0, 0.0)
                    }))
            };
            if let Some(rate) = free_rate { self.samples.predict(id, m.driven_rate.proxy_stride, rate); }
            m.board_flight = flight_board;
            (m.predicted, b.velocity.linear[id], b.velocity.spin[id]) = prediction;
            let angular_impulse = input.twist != Vec3::ZERO || input.blast_twist != Vec3::ZERO;
            if input.push != Vec3::ZERO || angular_impulse {
                let delta = (b.velocity.linear[id] - input.linear, if angular_impulse { b.velocity.spin[id] - input.spin } else { Vec3::ZERO });
                if delta.0 != Vec3::ZERO || delta.1 != Vec3::ZERO {
                    b.drive_samples.record(id, m.root, first, clock, delta);
                }
            }
        }
        self.prepared = b.awake.len();
    }

    fn gather(&mut self, state: &mut State, setup: &gravity::Setup, frame: Frame<'_>, updated: bool) {
        loop {
            // A linked awake body wakes its partner. Leave unrelated sleeping mechanisms alone.
            let mut woke = false;
            for [a, b] in self.sources.connections.iter().map(|c| c.bodies).chain(self.sources.rows.iter().map(|r| r.bodies)) {
                let bodies = &self.bodies;
                if !bodies.live(a) || !bodies.live(b) { continue; }
                if bodies.meta[a].world != bodies.meta[b].world || bodies.meta[a].held || bodies.meta[b].held { continue; }
                let active = |id| bodies.inv_mass[id] > 0.0 && !self.sleep.sleeping(id);
                if !active(a) && !active(b) { continue; }
                for id in [a, b] {
                    if self.sleep.sleeping(id) {
                        woke |= self.sleep.wake(&mut self.bodies, id, &mut self.events);
                    }
                }
            }
            self.sleep_changed |= woke;
            self.prepare(state, setup, frame);
            if woke { continue; }
            if self.sleep_changed {
                self.broad.sleeping_changed(&self.bodies, &mut self.sleep);
                self.sleep_changed = false;
            }
            self.cover_ground(state, setup, frame.dt, updated.then_some(frame.gravity));
            loop {
                // A wake can add a moving obstacle on any pass around this loop.
                humanoid::walk::mixed::guard(self, state, frame);
                self.broad.find(&self.bodies, frame.dt, solver::MARGIN, updated.then_some(frame.gravity), self.events.touch_groups(state, frame.workspace));
                if !self.expand_deferred_in_pairs(frame.reflection, state) {
                    break;
                }
            }
            if !frame.fixed && !self.broad.wake.is_empty() {
                let b = &self.bodies;
                let tick = frame.schedule.first + frame.schedule.slice;
                let broad = &mut self.broad;
                broad.wake.clear();
                broad.pairs.retain(|&pair| {
                    let (a, c) = (&b.shapes[pair.0], &b.shapes[pair.1]);
                    if b.inv_mass[a.body] == 0.0 || b.inv_mass[c.body] == 0.0 { return true; }
                    let rest = if self.sleep.sleeping(a.body) { a.body }
                        else if self.sleep.sleeping(c.body) { c.body }
                        else { return true };
                    if (matches!(a.shape, Shape::Ball { .. }) || matches!(c.shape, Shape::Ball { .. }))
                        && [a, c].into_iter().all(|p| matches!(p.shape, Shape::Ball { .. } | Shape::Box { .. })
                            && b.meta[p.body].parts.len() == 1 && b.meta[p.body].shapes.len() == 1)
                        && !wake_start(b, pair, tick) {
                        broad.deferred.push(pair);
                        return false;
                    }
                    broad.wake.push(rest);
                    true
                });
                if !broad.deferred.is_empty() {
                    broad.touch_pairs.retain(|p| broad.deferred.binary_search(p).is_err());
                }
            }
            if self.broad.wake.is_empty() { break; }
            for &id in &self.broad.wake { self.sleep_changed |= self.sleep.wake(&mut self.bodies, id, &mut self.events); }
        }
        let b = &mut self.bodies;
        if !b.waking.is_empty() {
            self.broad.pairs.extend(b.waking.iter().map(|row| row.0));
            self.broad.pairs.sort_unstable();
            self.broad.pairs.dedup();
        }
        self.contacts.pairs(&self.broad.pairs);
        self.sources.world_clock.reset(frame.fixed);
        b.pair_epoch += 1;
        for pair in &self.broad.deferred {
            for id in [b.shapes[pair.0].body, b.shapes[pair.1].body] {
                if !self.sleep.sleeping(id) { b.meta[id].near = true; }
            }
        }
        for pair in self.broad.pairs.iter().chain(&self.broad.held) {
            for id in [b.shapes[pair.0].body, b.shapes[pair.1].body] {
                b.meta[id].near = true;
                b.meta[id].single_pair = b.meta[id].pair_epoch != b.pair_epoch;
                b.meta[id].pair_epoch = b.pair_epoch;
            }
        }
        for pair in &self.broad.touch_pairs {
            let (a, c) = (&b.shapes[pair.0], &b.shapes[pair.1]);
            for id in [a.body, c.body] {
                b.meta[id].near = true;
                // A sensor observes a body's own starts. Only a potentially
                // solid approach needs fine steps before it has a contact row.
                if b.meta[id].pair_epoch != b.pair_epoch && a.collidable && c.collidable && a.allows(c) {
                    b.meta[id].stride = 1;
                }
            }
        }
    }

    fn mechanism_rates(&mut self, state: &State, frame: Frame<'_>) {
        self.driven_bodies.clear();
        self.islands.begin(self.bodies.meta.len(), &self.bodies.awake);
        let b = &mut self.bodies;
        let islands = &mut self.islands;
        for ([a, c], owner) in self.sources.connections.iter().map(|edge| (edge.bodies, Some(edge.owner)))
            .chain(self.sources.rows.iter().map(|r| (r.bodies, r.mechanism))) {
            // A bob approaching another mechanism shares its constraint
            // clock even before the two shapes touch.
            for (id, other) in [(a, c), (c, a)] {
                if !b.live(id) || b.meta[id].pair_epoch != b.pair_epoch || b.inv_mass[id] == 0.0 { continue; }
                let rate = &mut b.meta[id].driven_rate;
                if !frame.fixed && b.inv_mass.get(other) == Some(&0.0)
                    && owner.and_then(|owner| state.dom.get(owner)).is_some_and(|o| Some(o.class) == self.names.prismatic) {
                    rate.slider = true;
                } else {
                    rate.ceiling = Some(0);
                }
            }
            if b.live(a) && b.live(c) && b.meta[a].prepared && b.meta[c].prepared && b.meta[a].world == b.meta[c].world {
                islands.join(a, c);
            }
        }
        if !self.broad.pairs.is_empty() || !self.broad.held.is_empty() {
            self.select_contact_rates(frame);
        }
        let b = &mut self.bodies;
        let islands = &mut self.islands;
        for connection in &self.sources.connections {
            let Some(obj) = state.dom.get(connection.owner) else { continue };
            let [body, partner] = connection.bodies;
            if !frame.fixed && body != partner && Some(obj.class) == self.names.humanoid
                && b.live(partner) && b.inv_mass[partner] == 0.0 {
                b.drive_samples.anchored_support(body, frame.schedule.first);
            }
            // Studio 0.747 springs-and-lengths and the adaptive gain sweep: the loaded
            // linear spring took two intervals; torsion and moderate alignment took one.
            // In both moving-jump captures the active humanoid controller updated every fine tick.
            let stride = if frame.fixed || Some(obj.class) == self.names.humanoid { 1 } else if Some(obj.class) == self.names.spring || self.names.align_position.is_some_and(|(class, name)|
                class == obj.class && state.dom.number(connection.owner, name).is_some_and(|r| r >= 100.0)) { 2 } else { 4 };
            for id in connection.bodies {
                if !b.live(id) || !b.meta[id].prepared { continue; }
                let m = &mut b.meta[id];
                // The pivot takes each fine interval in its first callback, even beside a free
                // witness advancing six or seven (Studio 0.751, fuzz socket-52 and universal-279).
                let pivot_birth = m.first && body != partner && self.names.pivots.contains(&Some(obj.class));
                let mut limit = if pivot_birth { 1 } else { stride };
                let stride = m.stride.min(limit);
                // The spring joins its own half-step grid at birth. In springs-and-lengths it
                // starts [1,2] beside a three-tick free body and [1,1,2] beside a six-tick body.
                if m.first && stride == 2 && Some(obj.class) == self.names.spring
                    && let Some(change) = &mut m.rate_change
                    && let Some(left @ 1..=4) = change.tick.checked_sub(frame.schedule.first)
                {
                    change.tick = frame.schedule.first + 1 + ((left - 1) & (stride - 1));
                }
                let torsion = Some(obj.class) == self.names.torsion;
                // Free and independently driven cubes share the same swept
                // volume rule. The rim-speed estimate for links makes a cube
                // running at 18 rad/s split its step (torque-start).
                let other = if id == body { partner } else { body };
                let fixed_goal = self.names.align_position.is_some_and(|(class, _)| obj.class == class)
                    && b.inv_mass.get(other) == Some(&0.0);
                let independent = (body == partner || fixed_goal) && m.pair_epoch != b.pair_epoch && !m.held && b.inv_mass[id] > 0.0
                    && matches!(m.flight_shape, FlightShape::Cube { .. } | FlightShape::Ball { .. });
                if stride > 1 && !independent {
                    limit = limit.min(angular_stride(m, b.velocity.spin[id].length_squared(), torsion, frame.schedule.first));
                }
                m.stride = m.stride.min(limit);
                // Coupled bodies keep the mechanism/contact clock selected above. An
                // independent drive can change the speed grade at the next world slot.
                if m.driven_rate.coupled && m.driven_rate.slider {
                    m.driven_rate.ceiling = Some(limit);
                } else if body != partner && !fixed_goal || m.pair_epoch == b.pair_epoch {
                    m.driven_rate.ceiling = Some(0);
                } else if !frame.fixed && independent {
                    if m.driven_rate.ceiling.is_none() { self.driven_bodies.push(id); }
                    m.driven_rate.ceiling = Some(m.driven_rate.ceiling.unwrap_or(4).min(limit));
                }
            }
        }
        let members = || self.sources.connections.iter().flat_map(|edge| edge.bodies).chain(self.sources.rows.iter().flat_map(|r| r.bodies));
        for id in members() {
            if b.live(id) && b.meta[id].prepared {
                let root = islands.root(id);
                islands.stride[root] = islands.stride[root].min(b.meta[id].stride);
                islands.rate_change[root] = islands.rate_change[root].max(b.meta[id].rate_change);
            }
        }
        for id in members() {
            if b.live(id) && b.meta[id].prepared {
                let root = islands.root(id);
                b.meta[id].stride = islands.stride[root];
                b.meta[id].rate_change = islands.rate_change[root];
            }
        }
        if frame.schedule.count > 0 { self.driven_starts(frame.schedule); }
        self.bodies.drive_samples.select(&self.bodies.meta, frame.schedule.first);
    }

    fn select_contact_rates(&mut self, frame: Frame<'_>) {
        if frame.fixed { return; }
        let bodies = &mut self.bodies;
        let down = frame.gravity.normalize_or_zero();
        self.contacts.couple(bodies, &mut self.driven_bodies);
        let check_drives = !self.sources.connections.is_empty();
        for pair in self.broad.pairs.iter().chain(&self.broad.held) {
            let (a, b) = (&bodies.shapes[pair.0], &bodies.shapes[pair.1]);
            let (i, j) = (a.body, b.body);
            if bodies.meta[i].driven_rate.coupled || bodies.meta[j].driven_rate.coupled { continue; }
            // A newborn mobile pair keeps its birth clock. In rocket-contact-start the
            // touching and free controls took the same fine prefix and final coarse step.
            if bodies.inv_mass[i] > 0.0 && bodies.inv_mass[j] > 0.0 && bodies.meta[i].first && bodies.meta[j].first {
                continue;
            }
            // On the airborne rolling-drum cart, overlapping hinged drums shared the bed's
            // translation. Both native traces kept a single 60 Hz interval before landing.
            if !frame.fixed && check_drives && bodies.inv_mass[i] > 0.0 && bodies.inv_mass[j] > 0.0
                && self.islands.root(i) == self.islands.root(j) && bodies.velocity.spin[i] == bodies.velocity.spin[j]
                && bodies.velocity.linear[j] == bodies.velocity.linear[i] + bodies.velocity.spin[i].cross(bodies.pos[j] - bodies.pos[i]) {
                continue;
            }
            if !frame.fixed && down != Vec3::ZERO && bodies.inv_mass[i] > 0.0 && bodies.inv_mass[j] > 0.0
                && (unloaded_box_faces(bodies, a, b, down)
                    || on_mobile_support(bodies, a, b, down, frame.gravity) || on_mobile_support(bodies, b, a, down, frame.gravity)) {
                continue;
            }
            for (moving, other) in [(a, b), (b, a)] {
                let id = moving.body;
                // A projected broadphase overlap is not a contact. Keep a
                // sphere's speed grade up to its first impulse, including on
                // a slope or the edge of a box (drop/ball-corner-high).
                let m = &bodies.meta[id];
                let linear = bodies.velocity.linear[id];
                // A rolling sphere keeps its last rate up to the first
                // overlapping start. An approaching mechanism can already
                // require finer steps on the other side of the pair.
                if bodies.inv_mass[other.body] > 0.0 && bodies.inv_mass[id] > 0.0
                    && m.driven_rate.ceiling != Some(0) && bodies.meta[other.body].driven_rate.ceiling != Some(0)
                    && separated_sphere(moving, other) { continue; }
                // A partial footprint changes the contact polygon. An
                // independent part keeps its grade until a correction
                // at the edge or at landing interrupts its coarse step.
                let by_slab = m.single_pair && !m.constrained && matches!(m.flight_shape, FlightShape::Cube { .. } | FlightShape::Block { .. })
                    && matches!(moving.shape, Shape::Box { .. }) && other.pose.rot.y_axis == Vec3::Y
                    && matches!(other.shape, Shape::Box { half } if half.y < half.x.min(half.z));
                let dropping = matches!(moving.shape, Shape::Box { .. }) && m.single_pair
                    && other.pose.rot.y_axis == Vec3::Y && moving.pose.pos.y > other.pose.pos.y
                    && (m.activity.vertical().is_some() || (linear.y <= -1.0 && linear.with_y(0.0) == Vec3::ZERO
                        && bodies.velocity.spin[id] == Vec3::ZERO && moving.pose.rot.y_axis == Vec3::Y)
                        || m.level_support && m.driven_rate.continuing(frame.schedule.first + frame.schedule.slice));
                let rolling = matches!(moving.shape, Shape::Ball { .. }) && matches!(other.shape, Shape::Box { .. } | Shape::Ball { .. });
                // The approaching marbles in peg-board keep their
                // individual speed grades through the first common
                // impact. Neither forces the other to 240 Hz.
                let peer = bodies.inv_mass[other.body] > 0.0 && matches!(other.shape, Shape::Ball { .. })
                    && bodies.meta[other.body].parts.len() == 1 && bodies.meta[other.body].shapes.len() == 1
                    && other.pose.pos == bodies.pos[other.body] && bodies.meta[other.body].driven_rate.ceiling != Some(0);
                let still = bodies.inv_mass[other.body] == 0.0 && bodies.velocity.spin[other.body] == Vec3::ZERO
                    && bodies.velocity.linear[other.body] == Vec3::ZERO;
                if (rolling || dropping && matches!(other.shape, Shape::Box { .. }))
                    && bodies.meta[id].parts.len() == 1
                    && bodies.meta[id].shapes.len() == 1 && moving.pose.pos == bodies.pos[id]
                    && bodies.inv_mass[id] > 0.0 && (still || rolling && peer)
                    || by_slab && bodies.inv_mass[id] > 0.0 && bodies.inv_mass[other.body] == 0.0
                        && bodies.velocity.spin[other.body] == Vec3::ZERO && bodies.velocity.linear[other.body].y == 0.0 {
                    if bodies.meta[id].driven_rate.ceiling.is_none() {
                        bodies.meta[id].driven_rate.ceiling = Some(4);
                        self.driven_bodies.push(id);
                    }
                    continue;
                }
                if bodies.inv_mass[id] == 0.0 { continue; }
                if matches!(moving.shape, Shape::Ball { .. }) { bodies.meta[id].driven_rate.ceiling = Some(0); }
                if bodies.meta[id].stride == 1 { continue; }
                let m = &mut bodies.meta[id];
                let stride = if bodies.inv_mass[other.body] == 0.0 {
                    let spin = bodies.velocity.spin[id];
                    let velocity = bodies.velocity.linear[id] + spin.cross(moving.pose.pos - bodies.pos[id]);
                    static_contact_stride(moving, other, velocity, spin, down, frame.gravity, m.parts.len() == 1 && m.shapes.len() == 1)
                } else { 1 };
                m.stride = m.stride.min(stride);
            }
        }
    }

    fn advance(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup, schedule: rows::Schedule, mut edits: SceneEdits) {
        let mut steady_scene = edits == SceneEdits::None;
        // (the walkers' frame paths read every rig's body as it is now)
        // (a body that fell asleep or woke since the last frame: the broadphase files it below, before any walker reads it)
        let mut walk_scene = matches!(edits, SceneEdits::None | SceneEdits::Poses) || edits == SceneEdits::Sleep && humanoid::walk::sleep_scene()
            || edits == SceneEdits::Motion && humanoid::walk::placed_scene();
        let dt = schedule.frame_dt;
        let workspace = engine.world().workspace;
        if let Some(value) = state.dom.number(workspace, self.names.gravity).map(|g| g as f32).filter(|g| g.is_finite()) { self.gravity = value; }
        let g = Vec3::NEG_Y * self.gravity;
        self.prepared = 0;
        self.bodies.drive_samples.expire(schedule.first);
        if !self.fallen.invalid_mass.items.is_empty() { self.fallen.retire_invalid_mass(engine, state, setup, &self.bodies); }
        self.broad.sleeping_changed(&self.bodies, &mut self.sleep);
        if !self.events.changed_parts.is_empty() {
            loop {
                self.broad.changed_touches(&self.bodies, &self.sleep, &self.events.changed_parts, self.events.touch_groups(state, workspace));
                if !self.expand_deferred_in_touch_pairs(&engine.reflection, state) {
                    break;
                }
            }
            self.events.sample(&self.bodies, &self.broad, state.sched.frame, events::TouchSample::Start, None);
            self.events.changed_parts.clear();
        }
        let fixed = self.fixed(state, workspace);
        if self.bodies.awake.is_empty() {
            self.sources.notify(state, &mut self.bodies, &self.broad, schedule);
            self.events.finish(state, &self.bodies, &self.sleep, schedule);
            return;
        }
        let steps = schedule.count;
        let stream = gravity::reach(state, &engine.reflection, setup, engine, &mut self.foci);
        let h = FINE_DT;
        let air = self.names.fluid.air(state, workspace);
        let frame = Frame { reflection: &engine.reflection, workspace, gravity: g, stream, dt, fixed, schedule, air };
        self.samples.begin(!fixed && steps >= 2);
        self.flights.expect(state, &self.bodies, walk_scene && air.is_none());
        self.prepare(state, setup, frame);
        self.flights.expect(state, &self.bodies, false);
        // (new ground is in no walker's frame path)
        if self.cover_ground(state, setup, dt, None) { (edits, steady_scene, walk_scene) = (SceneEdits::Other, false, false); }
        self.sources.notify(state, &mut self.bodies, &self.broad, schedule);
        self.sources.clear_rows();
        humanoid::walk::begin(state, steps);
        if walk_scene && humanoid::walk::advance(self, state, frame) {
            self.flights.discard();
            self.finish_frame(engine, state, setup, frame, false);
            return;
        }
        self.flights.fly(&mut self.bodies, g);
        if walk_scene { humanoid::walk::mixed::start(self, state, frame); }
        self.sources.connect(state, &self.bodies, &self.broad, schedule);
        let parallel_step = parallel::begin_step();
        self.gather(state, setup, frame, false);
        self.mechanism_rates(state, frame);
        self.sources.world_clock.reset(fixed);
        self.sources.notify(state, &mut self.bodies, &self.broad, schedule);
        if steps > 0 { self.sources.emit(state, &self.bodies, &self.broad, schedule); }
        let before = self.bodies.awake.len();
        if self.row_endpoints() {
            self.gather(state, setup, frame, false);
            self.row_endpoints();
            for &id in &self.bodies.awake[before..] { self.islands.activate(id); }
        }
        let mut emit_mask = self.sources.emission_mask(&self.bodies, schedule);
        if !self.broad.pairs.is_empty() || !self.broad.held.is_empty() || !self.broad.touch_pairs.is_empty()
            || !self.broad.deferred.is_empty() || emit_mask != 0
            || !self.sources.invalid_rotations.get_mut().is_empty() {
            // Studio 0.747 roll-spin: the decay of a sphere spinning against a plane was 0.0512949 to 0.0512953 per second.
            let decay = gravity::physical_spin_damping(h);
            let half_decay = gravity::physical_spin_damping(2.0 * h);
            let coarse_decay = gravity::physical_spin_damping(4.0 * h);
            let damping = |stride| match stride { 1 => decay, 2 => half_decay, _ => coarse_decay };
            let mut escaped = false;
            let pair_translations = humanoid::translation::enabled(state);
            for substep in 0..steps {
                let schedule = rows::Schedule { slice: substep, ..schedule };
                let tick = Substep { index: schedule.first.wrapping_add(substep), dt: h, gravity: g };
                let remaining = Frame { dt: (steps - substep) as f32 * h, schedule, ..frame };
                // Studio 0.747 events/removal-phase: an invalid coarse step can move its partner.
                // The next world tick removes the assembly, even between two of its own steps.
                if substep != 0 && !self.sources.invalid_rotations.get_mut().is_empty()
                    && self.retire_invalid_on_next_slice(engine, state, setup) {
                    self.gather(state, setup, remaining, true);
                    emit_mask = self.sources.emission_mask(&self.bodies, schedule);
                }
                let driven = substep != 0 && self.driven_starts(schedule);
                if substep != 0 && tick.index.is_multiple_of(4) {
                    escaped |= self.broad.deferred.iter().any(|&pair| wake_start(&self.bodies, pair, tick.index));
                }
                if substep != 0 { humanoid::walk::mixed::guard(self, state, remaining); }
                let emit = driven || emit_mask & (1 << (tick.index & 3)) != 0;
                if substep != 0 && !emit { self.sources.clear_rows(); }
                if substep != 0 && (emit || escaped) {
                    let already_awake = self.bodies.awake.len();
                    if escaped {
                        self.gather(state, setup, remaining, true);
                        if !fixed {
                            self.contacts.couple(&mut self.bodies, &mut self.driven_bodies);
                        }
                    }
                    if emit {
                        self.sources.notify(state, &mut self.bodies, &self.broad, schedule);
                        // Emission consumes the turn phase. Take the snapshot before that happens.
                        if edits == SceneEdits::Sleep && substep == 1 {
                            humanoid::walk::mixed::start(self, state, remaining);
                        }
                        // After a sleep change or a motion write the first ordinary tick has
                        // updated poses, bindings, rates, shapes and contacts. Check isolation
                        // again after any wake-ups in this tick's gather.
                        if edits != SceneEdits::Other {
                            humanoid::walk::slice::stage(self, state, remaining, edits == SceneEdits::Sleep);
                        }
                        self.sources.emit(state, &self.bodies, &self.broad, schedule);
                        if self.row_endpoints() {
                            self.gather(state, setup, remaining, true);
                            self.row_endpoints();
                        }
                    }
                    for &id in &self.bodies.awake[already_awake..] { self.islands.activate(id); }
                }
                escaped = false;
                let b = &mut self.bodies;
                humanoid::walk::mixed::park(b, state, &self.sources, emit_mask, remaining.schedule.count - remaining.schedule.slice);
                let mut count_contacts = false;
                for i in 0..b.awake.len() {
                    let id = b.awake[i];
                    if !b.meta[id].near { continue; }
                    let clock = b.meta[id].clock();
                    let Some((stride, dt)) = tick.duration(clock) else { continue };
                    // A late pair catches up only the physical intervals that actually began
                    // before this slice. A shifted 60 Hz body may have none.
                    if b.meta[id].through < substep {
                        b.correction.linear[id] = Vec3::ZERO;
                        b.correction.spin[id] = Vec3::ZERO;
                        for missed in b.meta[id].through..substep {
                            if let Some(stride) = clock.starting(schedule.first + missed) {
                                let elapsed = h * stride as f32;
                                let before = b.velocity.linear[id].y;
                                b.apply_gravity(id, b.own_gravity(id, g), elapsed);
                                let steer = b.steer(id, elapsed);
                                b.velocity.spin[id] *= damping(stride);
                                b.add_steer(id, steer);
                                b.integrate_pose(id, elapsed);
                                if let Some(history) = b.meta[id].activity.vertical_mut() {
                                    history.solved.observe(schedule.first + missed, stride, before,
                                        b.velocity.linear[id].y, b.pos[id].y, g != Vec3::ZERO, false);
                                }
                            }
                        }
                    }
                    // An ascending sphere can leave the broadphase within
                    // this callback. Its remaining free steps still count
                    // toward the same velocity history as the rebound.
                    let impulse = b.drive_samples.at_physical_start(id, b.meta[id].root, tick.index);
                    if b.meta[id].pair_epoch == b.pair_epoch || b.meta[id].activity.vertical().is_some() {
                        b.meta[id].driven_rate.contacts = 0;
                        count_contacts |= !b.meta[id].single_pair && b.meta[id].driven_rate.ceiling == Some(4);
                        // A script impulse participates in the solve, but
                        // cannot create restitution on a resting contact.
                        let (push, twist) = impulse.unwrap_or_default();
                        b.before_contact_forces.linear[id] = b.velocity.linear[id] - push;
                        b.before_contact_forces.spin[id] = b.velocity.spin[id] - twist;
                    }
                    b.apply_gravity(id, b.own_gravity(id, g), dt);
                    let steer = b.steer(id, dt);
                    if let Some((_, twist)) = impulse {
                        b.velocity.spin[id] = (b.velocity.spin[id] - twist) * damping(stride) + twist;
                    } else { b.velocity.spin[id] *= damping(stride); }
                    b.add_steer(id, steer);
                    b.correction.linear[id] = Vec3::ZERO;
                    b.correction.spin[id] = Vec3::ZERO;
                }
                if !self.broad.touch_pairs.is_empty() {
                    let sample = if substep == 0 { events::TouchSample::Start } else { events::TouchSample::Step };
                    self.events.sample(b, &self.broad, state.sched.frame, sample, Some(tick));
                }
                // (the patches subscribed parts are in, before this substep's contact solve: summaries.rs)
                if self.summaries.recording() {
                    let time = state.sched.time() - (steps - 1 - substep) as f64 * f64::from(h);
                    self.summaries.record(b, &self.contacts, &self.sleep, tick, time);
                }
                if count_contacts {
                    for (pair, _) in &self.contacts.current {
                        let (a, c) = (&b.shapes[pair.0], &b.shapes[pair.1]);
                        for (moving, other) in [(a, c), (c, a)] {
                            let m = &mut b.meta[moving.body];
                            if !m.single_pair && m.driven_rate.ceiling == Some(4) && !separated_sphere(moving, other) {
                                m.driven_rate.contacts = m.driven_rate.contacts.saturating_add(1);
                            }
                        }
                    }
                }
                humanoid::walk::tick::solve(state, b, &mut self.sources.rows, tick, |b, rows| {
                    self.solver.step(b, &mut self.contacts, &mut self.islands, rows, &self.sources.point_starts, tick);
                });
                b.waking.clear();
                if emit || substep == 0 { self.sources.solved(); }
                for i in 0..b.awake.len() {
                    let id = b.awake[i];
                    if !b.meta[id].near { continue; }
                    let clock = b.meta[id].clock();
                    let Some((stride, dt)) = tick.duration(clock) else { continue };
                    // A resize or gravity change rechecks the old sleeping
                    // pose. It must test the full reaction to the new load.
                    if !b.meta[id].recheck && b.meta[id].level_support && b.meta[id].contact && !b.meta[id].constrained
                        && b.correction.linear[id].length_squared() <= super::sleep::in_kinds::LINEAR.powi(2)
                        && super::sleep::level_settled(b.meta[id].quiet, substep) { continue; }
                    if b.meta[id].contact || b.meta[id].constrained {
                        self.samples.record(i, tick.index, stride, b.pos[id], b.rot[id]);
                    }
                    if pair_translations && stride == 1 && b.meta[id].pair_epoch != b.pair_epoch
                        && let Some(origin) = humanoid::translation::completed(state, id, tick.index) {
                        b.integrate_pose_from(id, origin, 2.0 * dt, dt);
                    } else { b.integrate_pose(id, dt); }
                    if b.meta[id].driven_rate.ceiling.is_some_and(|limit| limit > 0) {
                        let delta = b.rot[id] * b.meta[id].driven_rate.origin.1.conjugate();
                        let correction = b.correction.linear[id] * dt;
                        b.meta[id].driven_rate.promote |= promotes(delta, b.velocity.spin[id] * dt,
                            (b.velocity.linear[id] + b.correction.linear[id]) * dt, correction);
                    }
                    // On the first interrupted start the full velocity
                    // solve uses the borrowed width. A further start in
                    // this callback samples the pose on its original grid.
                    let width = usize::from(b.meta[id].driven_rate.interrupted_width).max(stride);
                    b.meta[id].through = substep + width;
                    if width != stride { b.meta[id].last_pose_dt = h * width as f32; }
                    if !b.meta[id].constrained && b.meta[id].activity.vertical().is_some() {
                        let contact = b.meta[id].contact;
                        if let Some(history) = b.meta[id].activity.vertical_mut() {
                            history.solved.observe(tick.index, stride, b.before_contact_forces.linear[id].y,
                                b.velocity.linear[id].y, b.pos[id].y, g != Vec3::ZERO, contact);
                        }
                    }
                    if !escaped && substep + stride < steps && (b.meta[id].contact || b.meta[id].constrained) {
                        escaped = self.broad.escaped(b, id, dt, g);
                    }
                }
                escaped = humanoid::walk::mixed::integrate(b, &self.broad, state, remaining, escaped);
                if crate::testing::on() {
                    humanoid::walk::mixed::capture(b, &self.broad, &self.sources, &self.contacts, state, remaining, escaped);
                }
                if steady_scene && !escaped && humanoid::steady::after_substep(state, b, &self.broad, h, substep, steps) { break; }
                if steady_scene && substep == 0 && !escaped
                    && humanoid::walk::advance(self, state, Frame { schedule: rows::Schedule { slice: 1, ..schedule }, ..frame }) {
                    for slice in 1..steps { self.driven_starts(rows::Schedule { slice, ..schedule }); }
                    break;
                }
            }
        }
        // Release warm physics workers before free-flight finalization, sleep, and single-threaded DOM write-back.
        drop(parallel_step);
        self.finish_frame(engine, state, setup, frame, steps > 0);
    }

    fn finish_frame(&mut self, engine: &Engine, state: &mut State, setup: &gravity::Setup, frame: Frame<'_>, emitted: bool) {
        let Frame { gravity: g, workspace, dt, .. } = frame;
        let b = &mut self.bodies;
        humanoid::walk::finish(state, b, frame);
        super::super::humanoid::swimmers_pushed(state, &engine.reflection);
        for i in 0..b.awake.len() {
            let id = b.awake[i];
            let m = &mut b.meta[id];
            // A short callback can fall between two starts on the same
            // supporting face. No new manifold was sampled in that case.
            if m.level_support && !m.contact {
                m.level_support = m.near && m.single_pair && !m.constrained
                    && m.clock().intervals(frame.schedule.first, frame.schedule.count).iter().all(|&(_, n)| n == 0);
                m.contact = m.level_support;
            }
            if m.held || m.contact || m.constrained {
                let lost_axis = if matches!(m.flight_shape, FlightShape::Ball { .. }) {
                    b.velocity.spin[id] != Vec3::ZERO || b.velocity.linear[id].with_y(0.0) != Vec3::ZERO
                } else {
                    !m.level_support || b.velocity.spin[id].length() * m.radius >= super::sleep::in_kinds::RIM
                        || b.velocity.linear[id].with_y(0.0).length() >= super::sleep::in_kinds::LINEAR
                };
                if m.held || m.constrained || !m.single_pair || m.driven_rate.ceiling != Some(4) || lost_axis || m.activity.vertical().is_none() {
                    m.activity.clear();
                }
                m.flight_gravity = None;
                m.flight_width = 4;
                m.spin_until = 0;
                if !m.recheck && let Some((_, y, speed)) = m.activity.vertical().and_then(|h| h.solved.resting) {
                    // Rest can start inside a callback. Publish and sample
                    // touches from that pose, even before the speed clears.
                    b.velocity.linear[id].y = speed;
                    if b.pos[id].y != y {
                        b.pos[id].y = y;
                        b.place_shapes(id);
                    }
                }
                continue;
            }
            if let Some(history) = m.activity.vertical_mut() {
                history.solved = history.free;
                if let Some((_, y, speed)) = history.solved.resting {
                    m.predicted.single_pose = Some((m.start.with_y(y), None));
                    m.predicted.moved = Vec3::Y * (y - m.start.y);
                    m.predicted.linear.y = speed;
                }
            }
            if b.meta[id].near {
                // Swept bounds may intersect even when the shapes miss. Publish the exact free-flight trajectory.
                b.meta[id].near = false;
                b.pos[id] = b.meta[id].start;
                if b.rot[id] != b.meta[id].start_rot { b.orientation(id, b.meta[id].start_rot); }
            }
            let moved = b.meta[id].predicted;
            if let Some(board) = b.meta[id].board_flight { b.meta[id].board = Some(board); }
            b.pos[id] = moved.single_pose.map_or_else(|| b.pos[id] + moved.moved, |(p, _)| p);
            b.rotate(id, moved.turn);
            b.velocity.linear[id] = moved.linear;
            b.velocity.spin[id] = moved.omega;
            b.place_shapes(id);
        }
        self.samples.publish(b, frame.schedule.first + frame.schedule.count.saturating_sub(1));
        if !self.broad.touch_pairs.is_empty() {
            self.events.sample(b, &self.broad, state.sched.frame, events::TouchSample::Published, None);
        }
        for id in self.sources.invalid_rotations.get_mut().drain(..) {
            b.meta[id].invalid_rotation = true;
            b.meta[id].recheck = false;
            b.meta[id].quiet = 0.0;
        }
        if emitted { self.sources.record_support(b); }
        self.sources.keep_carried_awake(b);
        if self.sleep.finish(b, &mut self.islands, frame.schedule, g) {
            self.sleep_changed = true;
            // Retire the active solve even when the last awake part
            // sleeps and no sweep will replace the pair list. Only a
            // translated support can reuse the sleeping face.
            self.contacts.current.retain(|(pair, cache)| {
                let ids = [b.shapes[pair.0].body, b.shapes[pair.1].body];
                let Some(id) = ids.into_iter().find(|&i| self.sleep.sleeping(i)) else { return true };
                let m = &mut b.meta[id];
                if cache.len == 4 && cache.face_dt > 0.0 && m.level_support && m.single_pair {
                    m.sleeping_face = Some(Box::new((*pair, *cache)));
                }
                false
            });
        }
        self.events.finish(state, b, &self.sleep, frame.schedule);
        let height = self.fallen.height(state, workspace);
        let hooks = engine.hooks.borrow();
        let mut publication = gravity::Publication::default();
        for index in 0..b.awake.len() {
            let id = b.awake[index];
            let m = &mut b.meta[id];
            let count = if m.world == workspace && !m.held && !self.sleep.sleeping(id) { m.member_count() } else { 0 };
            m.publish_awake(&mut self.awake_parts, count);
            if std::mem::take(&mut b.meta[id].recheck) && self.sleep.sleeping(id) {
                let m = &mut b.meta[id];
                m.prepared = false;
                b.pos[id] = m.start;
                let rotation = m.start_rot;
                if b.rot[id] != rotation { b.orientation(id, rotation); }
                b.place_shapes(id);
                continue;
            }
            if self.sleep.sleeping(id) && !b.meta[id].contact && !b.meta[id].constrained
                && b.meta[id].activity.vertical().is_none() && b.meta[id].activity.free().is_none() {
                // The first zero-velocity sample of sleep-free had no additional displacement.
                b.pos[id] = b.meta[id].start;
                if b.rot[id] != b.meta[id].start_rot { b.orientation(id, b.meta[id].start_rot); }
                b.meta[id].predicted = Motion { moved: Vec3::ZERO, single_pose: None, turn: Quat::IDENTITY, centre: None, linear: Vec3::ZERO, omega: Vec3::ZERO };
                b.place_shapes(id);
            }
            let below = height.is_some_and(|height| b.meta[id].world == workspace && !b.meta[id].held && fallen::below_height(b, id, height));
            let m = &mut b.meta[id];
            m.prepared = false;
            if m.held { continue; }
            let mut motion = if m.near {
                let turn = if m.start_rot == b.rot[id] { Quat::IDENTITY } else { (b.rot[id] * m.start_rot.conjugate()).normalize() };
                Motion { linear: b.velocity.linear[id], omega: b.velocity.spin[id], moved: b.pos[id] - m.start, single_pose: None, turn,
                    centre: (turn != Quat::IDENTITY || b.velocity.spin[id] != Vec3::ZERO).then_some(m.start) }
            } else { m.predicted };
            motion.linear = b.velocity.linear[id];
            motion.omega = b.velocity.spin[id];
            // The joint graph owns visual followers. They receive the carrier's published transform
            // without becoming solver parts or participating in collision or geometry updates.
            let linked;
            let parts = if m.visual_parts != 0 {
                linked = joints::assembly_parts(state, &engine.reflection, m.root);
                &linked[..]
            } else { &b.parts[m.parts.clone()] };
            if below { self.fallen.parts.extend_from_slice(parts); }
            if m.invalid_rotation {
                // In events/fall-assembly-root and fall-visual-members each follower kept
                // its last finite pose and velocities through removal and reparenting.
                publication = gravity::Publication::default();
                gravity::publish_invalid_rotation(state, &engine.reflection, &hooks, setup, m.root, motion);
                m.valid = false;
                self.pending.add(m.root);
            } else {
                if motion.turn != Quat::IDENTITY {
                    m.settled = false;
                } else if !m.settled && !m.anchored && !m.constrained && parts.len() == 1 && !self.sleep.sleeping(id) {
                    m.settled = gravity::settle_rotation(state, setup, m.root, (dt * 240.0).round().max(1.0) as usize);
                }
                let translation = motion.turn == Quat::IDENTITY && motion.moved != Vec3::ZERO && (!m.near || m.support.is_some());
                let upright = m.constrained && !m.contact && motion.turn != Quat::IDENTITY && b.rot_mat[id].y_axis == Vec3::Y;
                let mut poses = (m.visual_parts == 0 && parts.len() > 1 && (translation || upright))
                    .then(|| (Pose { pos: b.pos[id], rot: b.rot_mat[id] }, &b.part_pose[m.parts.clone()]));
                if let Some((body, local)) = poses && !state.joints.attachments_of.is_empty() {
                    let root = body.compose(local[0]);
                    let at = glam::Affine3A::from_mat3_translation(root.rot, root.pos);
                    let placed = &mut self.pieces.poses;
                    placed.clear();
                    if joints::place_attached(state, &engine.reflection, parts, at, |pose| {
                        placed.push(Pose { pos: pose.translation.into(), rot: Mat3::from(pose.matrix3) });
                    }) {
                        poses = Some((Pose::IDENTITY, placed));
                    }
                }
                publication.publish(state, &engine.reflection, &hooks, setup, (m.root, parts), motion, poses);
            }
            if m.first && !m.anchored {
                self.fallen.departed.remove(&m.root);
                self.fallen.stepped.insert(m.root);
            }
            m.first = false;
        }
        if self.sleep_changed { b.compact_awake(&self.sleep); }
        let clear = anchored_first_frame();
        for index in 0..b.anchored_born.len() {
            let id = b.anchored_born[index];
            if clear && b.live(id) && b.meta[id].anchored { b.meta[id].first = false; }
        }
        b.anchored_born.clear();
    }
}
