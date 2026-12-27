//! Independent walking columns beside ordinary moving parts. Predict once,
//! but never rely on a loose part's velocity surviving a contact. Recheck
//! before each emission and every broadphase pass, including wake retries.
use super::{Bodies, Bounds, Controllers, Filter, Frame, Reach, H, Physics, Pose, State, Step, motion};
use glam::Vec3;

use super::physics::{broad::Broad, contact::Contacts, rows::Sources};
use super::super::steady::BodyState;

#[doc(hidden)]
pub use r_engine_kinds::world::physics::humanoid::walk::mixed::in_kinds;
#[doc(hidden)]
pub use r_engine_engine::world::physics::humanoid::walk::mixed::in_engine;
#[doc(hidden)]
pub use in_kinds::Region;
#[doc(hidden)]
pub use in_engine::{Mixed, Sample, Tick};

pub(in crate::world::physics) fn capture(b: &Bodies, broad: &Broad, sources: &Sources, contacts: &Contacts, state: &State, frame: Frame<'_>, escaped: bool) {
    let schedule = frame.schedule;
    let Some(handle) = &state.humanoids.control else { return };
    if handle.borrow().walkers.mixed.trace.is_some() {
        let mut controls = handle.borrow_mut();
        let mut tick = Tick { gathers: b.pair_epoch, escaped, rider: false, piece: false, states: Vec::new() };
        for &i in &b.awake {
            let m = &b.meta[i];
            if !m.near || m.through != schedule.slice + 1 || m.through >= schedule.count || !(m.contact || m.constrained) { continue; }
            if broad.escaped(b, i, H, frame.gravity) {
                if controls.activity.only_rider(i).is_some() { tick.rider = true; } else { tick.piece = true; }
            }
        }
        for r in &controls.rigs {
            let i = r.binding.body.unwrap();
            let (p, q, v, w) = BodyState::read(b, i).bits();
            let mut bits = p.to_vec();
            bits.extend(q);
            bits.extend(v);
            bits.extend(w);
            bits.extend(r.turning.snapshot());
            let f = r.feedback;
            bits.extend([f.ground, f.sampled, f.ladder, f.seat.is_some()].map(u32::from));
            bits.extend([f.age, f.airborne, f.speed, f.spin].map(f32::to_bits));
            bits.push(r.support_speed.map_or(u32::MAX, f32::to_bits));
            bits.push(b.meta[i].support.unwrap_or(usize::MAX) as u32);
            bits.push(b.meta[i].driven_rate.ceiling.unwrap_or(usize::MAX) as u32);
            tick.states.push(bits);
        }
        controls.walkers.mixed.trace.as_mut().unwrap().push(tick);
    }
    let Some((from, count)) = handle.borrow().walkers.mixed.force else { return };
    if schedule.slice < from { return; }
    let mask = sources.emission_mask(b, schedule);
    let mut controls = handle.borrow_mut();
    let released = &controls.rigs[..count];
    let mut sample = Sample {
        connections: sources.connections.iter().map(|edge| (edge.owner, edge.bodies)).collect(),
        mask,
        rows: Vec::new(),
        contacts: Vec::new(),
    };
    for row in &sources.rows {
        if !released.iter().any(|r| row.bodies.contains(&r.binding.body.unwrap())) { continue; }
        let mut bits = [row.target, row.compliance, row.min_impulse, row.max_impulse, row.impulse].map(f32::to_bits).to_vec();
        for j in row.jacobian {
            bits.extend(j.linear.to_array().map(f32::to_bits));
            bits.extend(j.angular.to_array().map(f32::to_bits));
        }
        sample.rows.push((row.bodies, row.mechanism, bits));
    }
    for (pair, cache) in &contacts.current {
        let mut bits = cache.normal.to_array().map(f32::to_bits).to_vec();
        for point in &cache.points[..cache.len] {
            bits.extend([point.feature, point.normal.to_bits()]);
            bits.extend(point.tangent.to_array().map(f32::to_bits));
        }
        sample.contacts.push(([pair.0, pair.1], bits));
    }
    controls.walkers.mixed.samples.push(sample);
}

/// Whether [`start`] leaves a frame ordinary when its moving obstacles outnumber twice the riders it would hold
/// (`R_ENGINE_WALK_MIXED_CROWDED`, on unless `0`). Off, such a frame takes the path, as before.
fn crowded() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::env_track::cached(crate::env_track::Key::R_ENGINE_WALK_MIXED_CROWDED, &ON, |value| value != Some("0"))
}

pub(in crate::world::physics) fn start(scene: &mut Physics, state: &State, frame: Frame<'_>) {
    let Some(handle) = &state.humanoids.control else { return };
    // A separate drive could add a row on the rider after prediction: each gather releases a rider one reaches
    // ([`guard`]), and each emission every rider when a row reaches one ([`park`]). (Before the borrow: the
    // Humanoid's own source reads the controllers.)
    let alone = scene.sources.only_source();
    let mut controls = handle.borrow_mut();
    let Controllers { rigs, steady, translation, walkers: batch, activity, .. } = &mut *controls;
    let each = batch.mixed.each;
    if !each && !alone { return; }
    let b = &mut scene.bodies;
    // A listener's touches stay with the ordinary step: a rider whose parts or floor could touch a listening part stays there too.
    let listening = scene.events.listening();
    if !batch.enabled || !batch.mixed.enabled || batch.pending || !batch.loose || steady.ordinary_rows() || translation.enabled
        || !each && activity.awake.len() >= b.awake.len() || frame.air.is_some() || !b.drive_samples.is_empty()
        || !scene.sources.invalid_rotations.get_mut().is_empty() || !each && listening { return; }
    // A floor connection is valid only on the stationary, anchored box
    // checked in Step::platform. Keep all other bodies in ordinary discovery.
    let start = frame.schedule.slice;
    let mixed = &mut batch.mixed;
    mixed.reset(b.meta.len());
    batch.results.clear();
    let mut step = Step { state, b, frame, decay: motion::turn_decay(H), platform: None, turned: batch.turned, adaptive: alone && translation.adaptive() };
    for (index, r) in rigs.iter().enumerate() {
        if r.drive.state == super::super::DEAD { continue; }
        let Some((_, i, part)) = b.slot(r.drive.root) else { return };
        if activity.only_rider(i) != Some(r.id) { return; }
        let radius = super::sensor_radius(&r.drive);
        mixed.sensors[i] = Some((part, radius, r.sensor));
        if start == 0 {
            let pose = Pose { pos: b.pos[i], rot: b.rot_mat[i] };
            let p = pose.compose(b.part_pose[part]).pos;
            let bounds = Bounds { lo: p - Vec3::splat(radius), hi: p + Vec3::splat(radius) };
            // (its body as it stands, which its frame's sweep holds: a reach that meets it now meets it then)
            let body = Bounds::walker_column(b, i, pose).unwrap_or(bounds);
            mixed.regions.push(Region { index, bounds, reach: Reach { region: bounds, body, filter: Filter::of(b, i, Some(r.sensor)) } });
        }
    }
    if start == 0 {
        mixed.screen(b, frame, rigs.len());
    }
    for (index, r) in rigs.iter().enumerate() {
        if r.drive.state == super::super::DEAD || start == 0 && mixed.blocked[index] { continue; }
        let Some(i) = r.binding.body else { continue };
        // Past changes stay in the clock to preserve its phase. Only a
        // pending non-fine interval can override a floor connection's stride.
        if b.meta[i].rate_change.is_some_and(|c| c.tick > frame.schedule.first + start && c.before != 1) { continue; }
        if let Some(runner) = step.ready(index, r, None).filter(|runner| !listening || !runner.touches(b)) { batch.results.push(runner); }
    }
    let Some(first) = batch.results.first() else { return };
    mixed.poses.resize(frame.schedule.count * rigs.len(), first.motion);
    if !step.predict::<true>(&mut batch.results, rigs, batch.packed, &mut mixed.poses) { return; }
    batch.results.retain(|r| r.clear(b, &scene.broad));
    if batch.results.is_empty() { return; }
    mixed.separate(b, &batch.results);
    for (i, m) in b.meta.iter().enumerate() {
        if !m.valid || m.anchored || mixed.floors[i].is_some() { continue; }
        if m.held || m.invalid_rotation || m.visual_parts != 0 || m.board.is_some() { return; }
        // A sleeping rider may publish a nonzero suspension velocity below
        // one position ulp. Its obstacle stays still until the sleep group wakes.
        if !m.prepared && (m.refresh || !scene.sleep.sleeping(i)
            && (b.velocity.linear[i] != Vec3::ZERO || b.velocity.spin[i] != Vec3::ZERO)) { return; }
        if mixed.sensors[i].is_some() || b.shapes[m.shapes.clone()].iter().any(|c| c.collidable) { mixed.obstacles.push(i); }
    }
    mixed.block(b, frame, 0..mixed.obstacles.len());
    for (index, r) in batch.results.iter().enumerate() {
        if scene.placed.iter().any(|&p| r.region.meets(p)) { mixed.blocked[index] = true; }
    }
    let mut held = 0;
    for (index, r) in batch.results.iter().enumerate() {
        let i = r.motion.body;
        mixed.riders[i] = Some((rigs[r.index].id, index));
        if mixed.blocked[index] {
            mixed.floors[i] = None;
            mixed.obstacles.push(i);
        } else {
            held += 1;
        }
    }
    if held == 0 { return; }
    // (a frame with more than twice as many moving obstacles as riders it holds stays ordinary: each obstacle is looked at again
    // on every tick of the frame ([`guard`]), and that costs more than the riders save (the speeds crowd: 47 riders held beside
    // 153 obstacles ran 6 % slower than with the path off, a clean take). Every path gives the same bits, so where the frame goes
    // changes no result.)
    if crowded() && mixed.obstacles.len() > 2 * held {
        for r in &batch.results {
            mixed.floors[r.motion.body] = None;
            mixed.riders[r.motion.body] = None;
        }
        return;
    }
    if batch.check && start != 0 {
        // Slice zero used the real sensor for every connection.
        mixed.expected.extend(scene.sources.connections.iter().map(|edge| (edge.owner, edge.bodies)));
    }
    if batch.stats.is_some() { eprintln!("MIX {} {} {} {}", state.sched.frame, start, held, mixed.obstacles.len()); }
    mixed.held = held;
    batch.pending = true;
    batch.full_ticks += held * (frame.schedule.count - start);
    if let Some(stats) = &mut batch.stats {
        if start == 0 { stats.whole += held; } else { stats.tails += held; }
    }
}

// The previous tick already installed the precise pose, shapes, velocities
// and motor phase. Removing the saved floor returns this rider to ordinary
// emission before it can interact. It remains visible in every gather.
pub(in crate::world::physics) fn guard(scene: &mut Physics, state: &State, frame: Frame<'_>) {
    let Some(handle) = &state.humanoids.control else { return };
    let mut controls = handle.borrow_mut();
    let batch = &mut controls.walkers;
    let mixed = &mut batch.mixed;
    if mixed.held == 0 { return; }
    let b = &mut scene.bodies;
    let mut next = 0;
    let mut linked = false;
    loop {
        let old = mixed.obstacles.len();
        mixed.block(b, frame, next..old);
        if crate::testing::on() && let Some((slice, count)) = mixed.force && slice == frame.schedule.slice {
            mixed.blocked[..count].fill(true);
        }
        for (index, r) in batch.results.iter().enumerate() {
            let i = r.motion.body;
            if !mixed.blocked[index] || mixed.floors[i].is_none() { continue; }
            mixed.floors[i] = None;
            mixed.obstacles.push(i);
            mixed.held -= 1;
            if crate::testing::on() { mixed.released += 1; }
            batch.full_ticks -= frame.schedule.count - frame.schedule.slice;
            if batch.stats.is_some() { eprintln!("RELEASE {} {} {}", state.sched.frame, frame.schedule.slice, i); }
        }
        if mixed.each && !linked {
            // A joint or mover connected to a rider: release it, and every rider its region then reaches, from this tick on.
            linked = true;
            for link in &scene.sources.connections {
                for &i in &link.bodies {
                    if let Some((id, index)) = mixed.riders[i] && link.owner != id { mixed.blocked[index] = true; }
                }
            }
            continue;
        }
        // No checkpoint remains to commit. Let this same tick use the
        // ordinary per-slice selection once the last rider has left.
        if mixed.held == 0 {
            batch.pending = false;
            return;
        }
        if old == mixed.obstacles.len() { break; }
        // A released rider is a moving obstacle on this same tick.
        next = old;
    }
}

// Keep all bodies visible to connection, contact and wake discovery.
// Skip only the force and integration loops, after the last row wake.
pub(in crate::world::physics) fn park(b: &mut Bodies, state: &State, sources: &super::physics::rows::Sources, mask: u8, ticks_left: usize) {
    let Some(handle) = &state.humanoids.control else { return };
    let mut controls = handle.borrow_mut();
    let Controllers { rigs, walkers: batch, .. } = &mut *controls;
    let mixed = &mut batch.mixed;
    if mixed.held == 0 { return; }
    // A row another mechanism emitted on a rider (a constraint reaching it since the gather): every rider takes this tick and the
    // rest of the frame on the ordinary path, which this emission already serves. Their earlier ticks are the ordinary ones.
    if mixed.each && sources.rows.iter().any(|row| row.bodies.iter().any(|&i| mixed.floors[i].is_some()
        && row.mechanism != mixed.riders[i].map(|(id, _)| id))) {
        for r in &batch.results { mixed.floors[r.motion.body] = None; }
        batch.full_ticks -= mixed.held * ticks_left;
        mixed.held = 0;
        batch.pending = false;
        return;
    }
    let mixed = &batch.mixed;
    if batch.check {
        // (the humanoids' own connections: another mechanism's, a hinge beside the crowd, is no rider's, and a tail's list took
        // every connection there was)
        let humanoid = |owner: crate::InstanceId| rigs.iter().any(|r| r.id == owner);
        assert!(mixed.expected.iter().copied().filter(|&(owner, _)| humanoid(owner))
            .eq(sources.connections.iter().filter(|edge| humanoid(edge.owner)).map(|edge| (edge.owner, edge.bodies))));
        if mixed.floors.iter().any(Option::is_some) { assert_eq!(mask, 0b1111); }
    }
    for r in &batch.results {
        let i = r.motion.body;
        if mixed.floors[i].is_none() { continue; }
        if batch.check {
            assert!(b.meta[i].near && b.meta[i].stride == 1 && b.meta[i].driven_rate.ceiling == Some(0));
            assert_ne!(b.meta[i].pair_epoch, b.pair_epoch);
        } else {
            b.meta[i].near = false;
        }
    }
}

pub(in crate::world::physics) fn integrate(b: &mut Bodies, broad: &super::physics::broad::Broad, state: &State, frame: Frame<'_>, escaped: bool) -> bool {
    let Some(handle) = &state.humanoids.control else { return escaped };
    let mut controls = handle.borrow_mut();
    let Controllers { rigs, walkers: batch, .. } = &mut *controls;
    let mixed = &batch.mixed;
    if mixed.held == 0 { return escaped; }
    let slice = frame.schedule.slice;
    let mut walker_escape = false;
    for r in &batch.results {
        let i = r.motion.body;
        if mixed.floors[i].is_none() { continue; }
        // Count only completed isolated slices, excluding released riders.
        if crate::testing::on() { batch.slices.count += 1; }
        let w = &mixed.poses[slice * rigs.len() + r.index];
        let rig = &mut rigs[r.index];
        if batch.check {
            super::check_motion(b, rig, w, state.sched.frame);
        } else {
            super::commit_one(b, rig, w, slice + 1, state.sched.frame);
        }
        // Even a lone rider can escape its individual shape sweeps. This
        // changes when the rest of the world gets another contact pass.
        if !walker_escape && (!escaped || batch.stats.is_some()) && slice + 1 < frame.schedule.count {
            walker_escape = broad.escaped(b, i, H, frame.gravity);
        }
    }
    if batch.stats.is_some() && walker_escape { eprintln!("MIXESC {} {} {}", state.sched.frame, slice, escaped); }
    escaped || walker_escape
}
