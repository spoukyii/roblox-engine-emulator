use glam::Vec3;
use rustc_hash::{FxHashMap, FxHashSet};
use crate::{Engine, InstanceId, Reflection, State, instance, signal::SignalId, value::Value, world::joints};
use super::collide::{self, Manifold};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::events::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::physics::events::in_engine;
#[doc(hidden)]
pub use r_engine_physics::world::physics::events::in_physics;
#[doc(hidden)]
pub use r_engine_services::world::physics::events::in_services;
use in_kinds::{BlastNames, PartPair, TouchNames, limb_owners};
#[doc(hidden)]
pub use in_kinds::{BOTH_ENDS, TouchPairs, TouchSample};
#[doc(hidden)]
pub use in_engine::{Events, Exclusions};
use in_services::withdraw_part;

#[doc(hidden)]
pub mod reports;

pub(crate) fn subscribe(engine: &Engine, state: &mut State, signal: SignalId) -> Result<(), crate::lua::Flow> {
    if let Some(&part) = state.physics.as_ref().and_then(|scene| scene.events.owners.get(&signal)) {
        sync_interest(engine, state, part, InterestChange::Connect)?;
    }
    Ok(())
}

pub(crate) fn disconnected(engine: &Engine, state: &mut State, signal: SignalId) {
    if let Some(&part) = state.physics.as_ref().and_then(|scene| scene.events.owners.get(&signal)) {
        let _ = sync_interest(engine, state, part, InterestChange::Disconnect);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InterestChange {
    Connect,
    Disconnect,
    CanTouch,
    /// A client got the server's TouchInterest of the part ([`reports::watch_copies`])
    Copied,
    /// The part became a part of a listening Humanoid's character (`Some`, with the Humanoid) or stopped being one ([`refresh_limbs`])
    Limb(Option<InstanceId>),
}

/// Studio 0.747 events/touch-lifecycle: the first listener creates TouchInterest, and the last
/// disconnect removes it. Muting keeps the connections. Re-enabling creates a fresh transmitter.
/// Deleting the child by hand leaves the listeners connected and a second Connect does not replace it.
pub(super) fn sync_interest(engine: &Engine, state: &mut State, part: InstanceId, change: InterestChange) -> Result<(), crate::lua::Flow> {
    let Some(names) = state.physics.as_ref().and_then(|scene| scene.events.names) else { return Ok(()) };
    if state.dom.get(part).is_none() { return Ok(()); }
    if state.dom.at(part).class == names.humanoid {
        sync_humanoid(engine, state, &names, part, change);
        return Ok(());
    }
    let can_touch = state.dom.boolean(part, names.can_touch) != Some(false);
    let copied = state.physics.as_ref().is_some_and(|scene| scene.events.reports.copied.contains(&part));
    let enabled = can_touch && (change == InterestChange::Connect || copied
        || instance::has_event_handlers(state, part, names.begin) || instance::has_event_handlers(state, part, names.end));
    let mut owned = state.physics.take().expect("installed physics state");
    let was_listening = owned.events.listening();
    // Both 0.747 events/touch-mute takes: the muted contact remains known to the other
    // endpoint. Only the part whose CanTouch returned to true receives the second Touched.
    if change == InterestChange::CanTouch && !can_touch { owned.events.mute_part(part); }
    let changed = if enabled { owned.events.interested.insert(part) } else { owned.events.interested.remove(&part) };
    // (a part of a listening Humanoid's character is watched as a listened part is, and makes no TouchInterest: only its own
    // listeners do)
    let limb_changed = match change {
        InterestChange::Limb(Some(humanoid)) => owned.events.limbs.insert(part, humanoid).is_none(),
        InterestChange::Limb(None) => owned.events.limbs.remove(&part).is_some(),
        _ => false,
    };
    let limb = owned.events.limbs.contains_key(&part);
    let watched = enabled || can_touch && limb;
    // (one the part's own listener watches already is no change)
    let limb_watch = limb_changed && !enabled && can_touch;
    if !changed && !limb_watch && (change != InterestChange::CanTouch || !was_listening) {
        state.physics = Some(owned);
        return Ok(());
    }
    // events/touch-sleep: connecting the floor at frame 48 reopens its resting
    // contact. Both endpoints receive TouchEnded followed by Touched.
    // (the copy of a TouchInterest made anew as CanTouch came back finds the muted contact, and goes on with it; a Humanoid's
    // listener is taken as a listener on each part of its character)
    let renewed = change == InterestChange::Copied && owned.events.touches.muted(part);
    let connected = matches!(change, InterestChange::Connect | InterestChange::Copied) || limb_changed && limb;
    if connected && !renewed { owned.events.reset_part(part); } else { owned.events.invalidate(part); }
    if let Some((_, body, index)) = owned.bodies.slot(part) {
        // Studio 0.751: creating or retiring touch interest wakes the
        // contact. Connecting another listener to a watched part, querying
        // GetTouchingParts, or deleting just the child leaves it asleep.
        if changed {
            let first = owned.broad.wake.len();
            owned.broad.wake_neighbours(&owned.bodies, body);
            for &other in &owned.broad.wake[first..] {
                owned.sleep_changed |= owned.sleep.wake_contact(&mut owned.bodies, other, &mut owned.events, owned.clock.next);
            }
            owned.broad.wake.truncate(first);
        }
        owned.events.changed_parts.push(part);
        let shapes = owned.bodies.part_shapes[index].clone();
        if can_touch && shapes.is_empty() && owned.events.listening() {
            owned.bodies.meta[body].resized_asleep |= owned.sleep.sleeping(body);
            owned.pending.add(part);
        }
        for collider in &mut owned.bodies.shapes[shapes] {
            collider.can_touch = can_touch;
            collider.interested = watched;
        }
    }
    // The first listener admits touch-only shapes. The last one releases them.
    let listening = owned.events.listening();
    if was_listening != listening && !owned.dirty {
        let b = &mut owned.bodies;
        for (body, meta) in b.meta.iter_mut().enumerate() {
            if !meta.valid { continue; }
            for index in meta.parts.clone() {
                let part = b.parts[index];
                let shapes = b.part_shapes[index].clone();
                let collidable = state.dom.boolean(part, owned.names.participation.collide) != Some(false);
                let can_touch = listening && state.dom.boolean(part, names.can_touch) != Some(false);
                let has_shapes = !shapes.is_empty();
                if !collidable && has_shapes != can_touch {
                    meta.resized_asleep |= owned.sleep.sleeping(body);
                    owned.pending.add(part);
                } else if listening {
                    let interested = owned.events.interested.contains(&part) || can_touch && owned.events.limbs.contains_key(&part);
                    for collider in &mut b.shapes[shapes] {
                        collider.can_touch = can_touch;
                        collider.interested = interested;
                    }
                }
            }
        }
    }
    state.physics = Some(owned);
    if !changed { return Ok(()); }
    // (the server takes its own away)
    let child = state.dom.find_child_of_class(part, names.transmitter).filter(|&child| enabled || !crate::loopback::is_copy(engine, child));
    if enabled && child.is_none() {
        let child = instance::create_named(state, &engine.reflection, names.transmitter, "TouchInterest");
        instance::set_parent(state, &engine.reflection, &engine.hooks.borrow(), child, Some(part))?;
    } else if !enabled && let Some(child) = child {
        instance::set_parent(state, &engine.reflection, &engine.hooks.borrow(), child, None)?;
        // events/touch-mute: the old transmitter fires AncestryChanged without Destroying.
        // Writing its Parent back to the part fails.
        state.dom.at_mut(child).set_flag(crate::dom::flags::PARENT_LOCKED, true);
    }
    Ok(())
}

/// Humanoid.Touched fires "when one of the humanoid's limbs comes in contact with another BasePart" (Roblox's Humanoid reference):
/// a listener on it watches each BasePart of its character, the Model the Humanoid is in, as one on the part would, those added
/// later too ([`refresh_limbs`]). A Studio play test (0.751) named the HumanoidRootPart among the limbs. Unlike a part's own
/// listener it makes no TouchInterest: the reference names none.
fn sync_humanoid(engine: &Engine, state: &mut State, names: &TouchNames, humanoid: InstanceId, change: InterestChange) {
    let listening = change == InterestChange::Connect || instance::has_event_handlers(state, humanoid, names.begin);
    let Some(scene) = &mut state.physics else { return };
    let changed = if listening { scene.events.humanoids.insert(humanoid) } else { scene.events.humanoids.remove(&humanoid) };
    if changed { update_limbs(engine, state, names); }
}

/// The character a Humanoid is in: its parent, a Model that is no Workspace.
fn character_of(state: &State, r: &Reflection, names: &TouchNames, humanoid: InstanceId) -> Option<InstanceId> {
    let character = state.dom.get(humanoid)?.parent?;
    let class = r.class(state.dom.at(character).class);
    (class.is_a(names.model) && !class.is_a(names.world_root)).then_some(character)
}

/// Makes the parts of the listening Humanoids' characters, and only those, the watched limbs.
fn update_limbs(engine: &Engine, state: &mut State, names: &TouchNames) {
    let Some(scene) = &mut state.physics else { return };
    scene.events.limbs_moved = false;
    let mut humanoids: Vec<InstanceId> = scene.events.humanoids.iter().copied().collect();
    humanoids.sort_unstable();
    let r = &engine.reflection;
    let mut next: FxHashMap<InstanceId, InstanceId> = FxHashMap::default();
    for humanoid in humanoids {
        let Some(character) = character_of(state, r, names, humanoid) else { continue };
        for part in state.dom.descendants_where(character, |node| r.class(node.class).is_a(names.part)) {
            next.entry(part).or_insert(humanoid);
        }
    }
    let limbs = &state.physics.as_ref().expect("installed physics state").events.limbs;
    let mut changes: Vec<(InstanceId, Option<InstanceId>)> = limbs.keys().filter(|part| !next.contains_key(part)).map(|&part| (part, None)).collect();
    changes.extend(next.iter().filter(|&(part, humanoid)| limbs.get(part) != Some(humanoid)).map(|(&part, &humanoid)| (part, Some(humanoid))));
    changes.sort_unstable();
    for (part, humanoid) in changes {
        let _ = sync_interest(engine, state, part, InterestChange::Limb(humanoid));
    }
    // (a freed part's own entry goes too)
    let events = &mut state.physics.as_mut().expect("installed physics state").events;
    events.limbs.retain(|part, _| next.contains_key(part));
}

/// Before a step: the limbs of the listening Humanoids, if one of them or a part of its character moved.
pub(super) fn refresh_limbs(engine: &Engine) {
    let mut state = engine.state.borrow_mut();
    let Some(names) = state.physics.as_ref().filter(|scene| scene.events.limbs_moved).and_then(|scene| scene.events.names) else { return };
    update_limbs(engine, &mut state, &names);
}

pub(super) fn install(engine: &std::rc::Rc<crate::Engine>) {
    install_explosions(engine);
    engine.hooks.borrow_mut().hierarchy_changed.push(Box::new(|state, _, _, _| {
        if state.ownership.client.is_some() && let Some(scene) = &mut state.physics { scene.events.reports.moved = true; }
    }));
    // (a listening Humanoid that moved, or a part that entered or left its character: refresh_limbs looks again)
    engine.hooks.borrow_mut().hierarchy_changed.push(Box::new(|state, id, old, new| {
        let Some(scene) = &mut state.physics else { return };
        if scene.events.humanoids.is_empty() || scene.events.limbs_moved { return; }
        let dom = &state.dom;
        let within = |node: Option<InstanceId>, character: InstanceId| node.is_some_and(|node| node == character || dom.is_descendant_of(node, character));
        scene.events.limbs_moved = scene.events.humanoids.iter().any(|&humanoid| id == humanoid
            || dom.get(humanoid).and_then(|node| node.parent).is_some_and(|character| within(old, character) || within(new, character)));
    }));
    let reflection = &engine.reflection;
    let Some(class) = reflection.class_id("BasePart") else { return };
    if let Some(anchored) = reflection.name_id("Anchored") {
        let r = reflection.clone();
        engine.hooks.borrow_mut().add_property_hook_for(&[anchored], Box::new(move |state, id, _| {
            if state.physics.as_ref().is_some_and(|scene| scene.awake_parts != 0)
                && state.dom.get(id).is_some_and(|obj| r.class(obj.class).is_a(class))
                && state.dom.boolean(id, anchored) == Some(true) {
                withdraw_part(state, &r, id, false, &mut FxHashSet::default());
            }
        }));
    }
}

/// BasePart:GetTouchingParts, which reads the parts where they are now, so it answers with physics off too.
pub(super) fn install_touching_parts(engine: &std::rc::Rc<Engine>) {
    let reflection = &engine.reflection;
    let (Some(class), Some(method), Some(collide), Some(touch)) = (reflection.class_id("BasePart"),
        reflection.name_id("GetTouchingParts"), reflection.name_id("CanCollide"), reflection.name_id("CanTouch")) else { return };
    let events: Vec<_> = ["Touched", "TouchEnded"].iter().filter_map(|name| reflection.name_id(name)).collect();
    // (without a physics scene, which keeps the parts listened to, by the part's own listeners)
    let listened = move |state: &State, part: InstanceId| match &state.physics {
        Some(scene) => scene.events.interested.contains(&part),
        None => events.iter().any(|&event| instance::has_event_handlers(state, part, event)),
    };
    engine.behaviors.borrow_mut().add_method(class, method, crate::services::method(move |lua, engine, part, _| {
        let root = joints::world_root(&engine.state.borrow(), &engine.reflection, part);
        let mut found = Vec::new();
        if let Some(world) = root.and_then(|root| crate::world::query::take_in_of(engine, root)) {
            use crate::world::{grid, query};
            let (own, centre, half) = {
                let state = engine.state.borrow();
                let own = query::solid(&state, engine, part);
                // Studio 0.747: at Size.X = 128 a saved tetrahedron reports a touching block at local X = 90.
                let (centre, half) = query::touch_reach(&state, &own);
                (own, centre, half)
            };
            // part_world, client and server 0.747: two freshly anchored overlapping blocks
            // both report the free block first, then each other, even before a physics step.
            query::walk_box(engine, world, centre - half, centre + half, grid::UNANCHORED, |near, _| {
                let state = engine.state.borrow();
                let own_collide = state.dom.boolean(part, collide) != Some(false);
                let own_touch = state.dom.boolean(part, touch) != Some(false);
                let own_interest = listened(&state, part);
                for (other, entry) in near {
                    if *other == part { continue; }
                    // Studio 0.747 events/touch-query: a listener on either side enables both readbacks.
                    // A zero gap returns no parts, while 0.01 studs of overlap does.
                    let reported = own_collide && entry.can_collide || own_touch && state.dom.boolean(*other, touch) != Some(false)
                        && (own_interest || listened(&state, *other));
                    if reported && parts_overlap(&state, &entry.solid, &own) {
                        found.push(*other);
                    }
                }
            });
        }
        crate::world::parts::list(lua, engine, &found)
    }));
}

/// Studio 0.747 events/touch-solids: the small box meets the cylinder's side and end but
/// misses the corner of its rectangular bounds. The tangency control in touch-query is empty, and an overlap must exceed
/// [`QUERY_OVERLAP`](crate::world::query::QUERY_OVERLAP) (Studio 0.749 query-exit: a ball flush with a
/// cylinder's side or a wedge's bottom turned 90 degrees is not touching).
pub(in crate::world) fn parts_overlap(state: &State, a: &crate::world::query::Solid, b: &crate::world::query::Solid) -> bool {
    let pose = |s: &crate::world::query::Solid| collide::Pose {
        pos: Vec3::from(s.frame.translation), rot: glam::Mat3::from(s.frame.matrix3),
    };
    let (a_pose, b_pose) = (pose(a), pose(b));
    let mut manifold = Manifold::default();
    let mut overlap = false;
    super::solver_colliders(state, a, |a, local_a, _, _| {
        let pa = a_pose.compose(local_a);
        super::solver_colliders(state, b, |b, local_b, _, _| {
            if overlap { return; }
            let pb = b_pose.compose(local_b);
            if collide::collide(&a, &pa, &b, &pb, 0.0, &mut manifold) {
                // A pair must overlap by more than QUERY_OVERLAP: flush parts are not touching.
                overlap = manifold.points[..manifold.len as usize].iter().any(|point| point.depth > crate::world::query::QUERY_OVERLAP);
            }
        });
    });
    overlap
}

fn install_explosions(engine: &std::rc::Rc<Engine>) {
    let Some(names) = BlastNames::resolve(&engine.reflection) else { return };
    // Both Studio 0.747 explosion-range takes read back radius in [0, 100] and
    // joint fraction in [0, 1]. BlastPressure preserved a negative assignment.
    for (name, upper) in [(names.radius, 100.0), (names.fraction, 1.0)] {
        let Some(info) = engine.reflection.class_property(names.class, name).cloned() else { continue };
        engine.behaviors.borrow_mut().add_setter(names.class, name, std::rc::Rc::new(move |lua, engine, blast, value| {
            let Value::Number(number) = crate::lua::convert::coerce(lua, engine, &info, &value)? else { return Ok(()) };
            crate::lua::instance::set_property(engine, blast, name, Value::Number(number.clamp(0.0, upper)));
            Ok(())
        }));
    }
    engine.state.borrow_mut().dom.count_of_class(names.class);
    let owner = std::rc::Rc::downgrade(engine);
    // Both client explosion-lifetime takes expired 162 frames after placement and
    // fired Hit again after reparenting. The two explosion-entry server intervals
    // crossed 2.75 seconds (2.76667 and 2.77083 seconds at the removal sample). Six of
    // the eight Studio 0.749 explosion-entry server takes removed every explosion 166
    // frames after it entered the game (the other two 167 and 170, one explosion each),
    // so the server removes at the first frame past 2.75 seconds, not on it.
    let lifetime = if engine.options.server() { 2.75 + 0.5 / 60.0 } else { 2.7 };
    engine.hooks.borrow_mut().hierarchy_changed.push(Box::new(move |state, id, old, new| {
        if state.dom.tracked_count(names.class) == 0 { return; }
        let Some(scene) = &mut state.physics else { return };
        let dom = &state.dom;
        if dom.at(id).class != names.class && dom.at(id).children.is_empty() { return; }
        let Some(owner) = owner.upgrade() else { return };
        // events/explosion-entry: an Explosion parented to ReplicatedStorage uses its
        // one activation there. Moving it into Workspace later did not fire Hit.
        let game = owner.world().game;
        let inside = |p| p == game || dom.is_descendant_of_home(p, game);
        if !new.is_some_and(inside) || old.is_some_and(inside) { return; }
        if dom.at(id).class == names.class {
            scene.events.arm(id, state.sched.now + lifetime);
        } else if let Some(slots) = dom.tracked_slots(names.class) {
            for &slot in slots {
                if let Some(e) = dom.id_at_slot(slot) && dom.is_descendant_of(e, id) { scene.events.arm(e, state.sched.now + lifetime); }
            }
        }
    }));
}

/// Studio 0.747 events/explosion-pulse and games/knockback-ring: Hit follows the same
/// frame's Heartbeat. The first velocity change appears at a later physics step.
pub(crate) fn heartbeat(engine: &Engine) {
    let mut state = engine.state.borrow_mut();
    let now = state.sched.now;
    loop {
        let Some(scene) = &mut state.physics else { return };
        let Some(&(when, id)) = scene.events.blast_expiries.front() else { break };
        if now + 1e-9 < when { break; }
        scene.events.blast_expiries.pop_front();
        scene.events.armed_blasts.remove(&id);
        if state.dom.get(id).is_some_and(|node| node.parent.is_some()) {
            drop(state);
            // The retained instance reports AncestryChanged and its Destroying handler stays silent.
            let _ = crate::lua::instance::set_parent(engine, id, None);
            state = engine.state.borrow_mut();
        }
    }
    let Some(scene) = &mut state.physics else { return };
    if scene.events.pending_blasts.is_empty() { return; }
    let Some(names) = scene.events.blast else { return };
    let mut pending = std::mem::take(&mut scene.events.pending_blasts);
    // At a shared expiry time Studio unparents the last-placed explosion first.
    for batch in pending.chunk_by(|a, b| a.0 == b.0) {
        scene.events.blast_expiries.extend(batch.iter().rev().copied());
    }
    drop(state);
    for (_, blast) in pending.drain(..).rev() { explode(engine, names, blast); }
    let mut state = engine.state.borrow_mut();
    let events = &mut state.physics.as_mut().expect("installed physics state").events;
    if events.pending_blasts.is_empty() { events.pending_blasts = pending; }
}

fn explode(engine: &Engine, names: BlastNames, blast: InstanceId) {
    use crate::world::{frame, gravity, grid, humanoid, parts, query};
    let workspace = engine.world().workspace;
    let (origin, radius, pressure, fraction, craters, setup) = {
        let state = engine.state.borrow();
        if state.dom.get(blast).is_none() || !state.dom.is_descendant_of_home(blast, workspace) { return; }
        let Some(setup) = state.gravity.setup.clone() else { return };
        let value = |name| state.dom.number(blast, name).unwrap_or_default() as f32;
        (state.dom.raw_get(blast, names.position).and_then(frame::vector_of).unwrap_or(Vec3::ZERO),
            // (held as a script's write is: a place file's can be past it)
            value(names.radius).clamp(0.0, 100.0), value(names.pressure), value(names.fraction),
            matches!(state.dom.raw_get(blast, names.kind), Some(Value::EnumItem(item)) if *item == names.craters), setup)
    };
    if radius.is_nan() || radius <= 0.0 { return; }
    if craters && pressure > 0.0 && let Some(terrain) = crate::world::terrain(engine, workspace) {
        crate::world::excavate_explosion_crater(engine, terrain, origin, radius);
    }
    let Some(world) = query::take_in_of(engine, workspace) else { return };
    let bounds = Vec3::splat(radius);
    query::walk_box(engine, world, origin - bounds, origin + bounds, grid::UNANCHORED, |near, _| {
        for &(part, entry) in near {
            if !entry.can_query { continue; }
            let radius_squared = match entry.solid.shape {
                query::Shape::Ball(r) => r * r,
                query::Shape::Cylinder(half_length, r) => half_length * half_length + r * r,
                _ => entry.solid.half_extents().length_squared(),
            };
            // Studio 0.747 events/explosion-extent: radius 10 reaches the 22-stud cube
            // (enclosing radius 19.05), and skips the 30-stud plate (21.22).
            // The 120×1×80 slab is skipped at blast radii 10 and 30 but hit at 100.
            // Both explosion-range takes exclude balls and cylinders at exactly twice
            // the blast radius while including the sample just inside (1.99 times).
            let enclosing_radius = radius_squared.sqrt();
            if enclosing_radius >= 2.0 * radius { continue; }
            // Both 0.747 explosion-contact-shapes and explosion-filters takes hit a ball's
            // box corner, missed a rotated box's world-bounds corner and skipped CanQuery=false.
            if !query::bounds_overlap_sphere(&entry.solid, origin, radius) { continue; }
            let centre = frame::translation(&entry.solid.frame);
            let offset = centre - origin;
            let distance = offset.length();
            let mut state = engine.state.borrow_mut();
            if instance::has_event_handlers(&state, blast, names.hit) {
                instance::fire_event(&mut state, blast, names.hit, vec![Value::Instance(part), Value::Number(distance as f64)]);
            }
            if pressure.is_nan() || pressure <= 0.0 { continue; }
            // Studio 0.747 events/explosion-joints: a 10-stud blast with fraction 0.5
            // detaches the joints at 2 and 5 studs, preserving the one at 8 and those under a ForceField.
            if fraction > 0.0 && distance <= radius * fraction
                && !humanoid::field_protects(&state, &engine.reflection, names.workspace, names.field, Some(part)) {
                drop(state);
                parts::break_joints(engine, &[part]);
                state = engine.state.borrow_mut();
            }
            let direction = offset.try_normalize().unwrap_or(Vec3::Y);
            let assembly = joints::assembly_parts(&mut state, &engine.reflection, part);
            let body = gravity::body_of(&state, &setup, &assembly);
            // Studio 0.747 events/explosion-shapes: at pressure 6080 a 4×2×1 block
            // receives 7 momentum units face-on or edge-on. The two-stud sphere receives
            // 4/3 and the 1×4×4 cylinder receives 17/3. Each depends on its enclosing radius.
            let impulse = direction * (pressure * radius_squared / 4560.0);
            let twist = impulse * (enclosing_radius * 0.5) + (centre - body.centre).cross(impulse);
            gravity::blast_impulse(&mut state, &engine.reflection, &setup, part, impulse, twist);
        }
    });
}
