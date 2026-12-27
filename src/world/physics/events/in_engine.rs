//! What the crate `engine` has of `world::physics::events`, which itself is in `motion`

use super::*;
use crate::reflection::NameId;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::collections::VecDeque;
use super::super::Substep;
use super::super::body::Bodies;
use super::super::broad::Broad;
use super::super::broad::Pair;
use super::super::sleep::Sleep;

#[doc(hidden)]
pub struct Events {
    #[doc(hidden)]
    pub names: Option<TouchNames>,
    groups: Option<NameId>,
    #[doc(hidden)]
    pub blast: Option<BlastNames>,
    #[doc(hidden)]
    pub pending_blasts: Vec<(f64, InstanceId)>,
    #[doc(hidden)]
    pub armed_blasts: FxHashSet<InstanceId>,
    #[doc(hidden)]
    pub blast_expiries: VecDeque<(f64, InstanceId)>,
    #[doc(hidden)]
    pub deferred_touches: bool,
    #[doc(hidden)]
    pub spent: Vec<InstanceId>,
    #[doc(hidden)]
    pub changed_parts: Vec<InstanceId>,
    #[doc(hidden)]
    pub owners: FxHashMap<SignalId, InstanceId>,
    #[doc(hidden)]
    pub interested: FxHashSet<InstanceId>,
    /// The Humanoids whose Touched has a listener ([`sync_humanoid`])
    #[doc(hidden)]
    pub humanoids: FxHashSet<InstanceId>,
    /// Their characters' parts, each with its Humanoid: watched as a listened part is, though they have no TouchInterest
    #[doc(hidden)]
    pub limbs: FxHashMap<InstanceId, InstanceId>,
    /// A listening Humanoid or a part of its character moved since [`refresh_limbs`] last looked
    #[doc(hidden)]
    pub limbs_moved: bool,
    #[doc(hidden)]
    pub touches: TouchPairs,
    /// A loopback session's touches of the parts a player owns
    #[doc(hidden)]
    pub reports: reports::Reports,
}

// Can this physical start end an open contact? A deferred gap is
// checked again when the callback publishes its last pose.
fn solid_gap(b: &Bodies, pieces: &[Pair], at_start: bool, dt: f32, m: &mut Manifold) -> bool {
    use super::super::solver::SLOP;
    let Pair(a, c) = pieces[0];
    let ids = [b.shapes[a].body, b.shapes[c].body];
    let guided = ids.iter().any(|&i| b.meta[i].driven_rate.ceiling == Some(0));
    let independent = ids.iter().any(|&i| {
        let body = &b.meta[i];
        body.stride > 1 || body.driven_rate.ceiling.is_some_and(|limit| limit > 0)
    });
    if ids.iter().all(|&i| b.inv_mass[i] > 0.0) {
        // A mechanism can open and close a gap as its other contacts
        // solve. Wait for the whole assembly before reporting that exit.
        let shared = ids.iter().all(|&i| !b.meta[i].single_pair);
        if shared && guided { return false; }
        if at_start || independent && !shared { return true; }

        // A rotating edge can cross the contact plane between starts.
        // Count a free rebound when relative translation dominates the
        // motion of both rims, even if both bodies also hit other parts.
        let [i, j] = ids;
        let rim = |id: usize| b.meta[id].radius * b.velocity.spin[id].length();
        return !guided && (b.velocity.linear[j] - b.velocity.linear[i]).length() > rim(i) + rim(j);
    }
    if independent { return true; }

    // The zero-margin pass missed. Only probe an existing pair for the
    // closest witnesses so the release tolerance cannot create a touch.
    let mut closest = None;
    let mut deepest = f32::NEG_INFINITY;
    for &Pair(i, j) in pieces {
        let (a, c) = (&b.shapes[i], &b.shapes[j]);
        if !collide::collide(&a.shape, &a.pose, &c.shape, &c.pose, SLOP, m) { continue; }
        for p in &m.points[..m.len as usize] {
            if p.depth > deepest {
                deepest = p.depth;
                closest = Some((p.pos, m.normal, a.body, c.body));
            }
        }
    }
    let Some((point, n, i, j)) = closest else { return true };
    let velocity = |id: usize| b.velocity.linear[id] + b.velocity.spin[id].cross(point - b.pos[id]);
    let speed = (velocity(j) - velocity(i)).dot(n);
    let gap = -deepest;
    // A rotating corner can recede while the body is still approaching.
    // A nearly stationary contact can stay within the gap for a whole
    // tick. Mechanisms resolve on the finer, quarter-frame grid.
    let close = gap <= if guided { 0.00025 } else { 0.001 };
    if close { return at_start && (guided || speed.abs() * dt >= gap); }
    at_start || speed <= 0.0 || (b.velocity.linear[j] - b.velocity.linear[i]).dot(n) >= 0.0
}

impl Events {
    pub fn new(r: &Reflection) -> Self {
        Self { names: TouchNames::resolve(r), groups: r.name_id("TouchesUseCollisionGroups"),
            blast: BlastNames::resolve(r), pending_blasts: Vec::new(), armed_blasts: FxHashSet::default(), blast_expiries: VecDeque::new(),
            deferred_touches: false, spent: Vec::new(), changed_parts: Vec::new(),
            owners: FxHashMap::default(), interested: FxHashSet::default(), humanoids: FxHashSet::default(), limbs: FxHashMap::default(),
            limbs_moved: false, touches: TouchPairs::default(),
            reports: reports::Reports::default() }
    }

    pub fn listening(&self) -> bool { !self.interested.is_empty() || !self.limbs.is_empty() }

    /// Whether the part's touches are watched: it has a listener, or it is a part of a character whose Humanoid's Touched has one.
    fn interesting(&self, part: InstanceId) -> bool {
        self.interested.contains(&part) || !self.limbs.is_empty() && self.limbs.contains_key(&part)
    }


    pub fn freed(&mut self, dom: &crate::dom::Dom, part: InstanceId) {
        if self.blast.is_some_and(|names| dom.at(part).class == names.class) { self.armed_blasts.remove(&part); }
        let Some(names) = self.names else { return };
        if let Some(signals) = dom.at(part).cold().signals.as_ref() {
            for signal in [names.begin, names.end].into_iter().filter_map(|name| signals.event(name)) {
                self.owners.remove(&signal);
            }
        }
        self.interested.remove(&part);
        if !self.humanoids.is_empty() && self.humanoids.remove(&part) { self.limbs_moved = true; }
        if !self.limbs.is_empty() { self.limbs.remove(&part); }
        self.invalidate(part);
    }

    pub fn touch_groups(&self, state: &State, workspace: InstanceId) -> Option<bool> {
        self.listening().then(|| self.groups.and_then(|name| state.dom.boolean(workspace, name)).unwrap_or(false))
    }

    #[doc(hidden)]
    pub fn arm(&mut self, blast: InstanceId, expiry: f64) {
        if self.armed_blasts.insert(blast) {
            self.pending_blasts.push((expiry, blast));
        }
    }

    pub fn flags(&self, state: &State, part: InstanceId) -> (bool, bool) {
        if !self.listening() { return (false, false); }
        let can_touch = self.names.is_some_and(|names| state.dom.boolean(part, names.can_touch) != Some(false));
        (can_touch, self.interested.contains(&part) || can_touch && self.interesting(part))
    }

    pub fn invalidate(&mut self, part: InstanceId) {
        self.touches.check_part(part, false);
    }

    #[inline]
    pub fn property_written(&mut self, part: InstanceId, placement: bool) {
        self.touches.check_part(part, placement);
    }

    pub fn group_changed(&mut self, part: InstanceId) {
        if self.touches.has_open(part) {
            self.changed_parts.push(part);
            self.reset_part(part);
        } else {
            self.touches.check_part(part, false);
        }
    }

    pub fn pivot_changed(&mut self, a: InstanceId, b: InstanceId) {
        if let Some(part) = [a, b].into_iter().find(|&p| self.interesting(p)) {
            self.changed_parts.push(part);
            if let Some(edge) = self.touches.find([a, b]) && !self.touches.edges[edge].scheduled {
                self.touches.edges[edge].scheduled = true;
                self.touches.check.push(edge);
            }
        }
    }

    #[doc(hidden)]
    pub fn reset_part(&mut self, part: InstanceId) {
        self.touches.check_part(part, false);
        if let Some(links) = self.touches.adjacent.get(part.index as usize) {
            for link in links {
                let touch = &mut self.touches.edges[link.edge];
                if touch.parts[link.end] == part { touch.restart(&mut self.touches.transitions); }
            }
        }
    }

    pub fn rigid_links_changed(&mut self, state: &mut State, reflection: &Reflection, bodies: &Bodies, ends: &[InstanceId]) {
        if self.touches.edges.len() == self.touches.free.len() { return; }
        for &end in ends {
            let Some(id) = bodies.find(end) else { continue };
            let previous = &bodies.meta[id];
            let members = &bodies.parts[previous.parts.clone()];
            if state.dom.get(previous.root).is_none() || !members.iter().any(|&part| self.touches.has_open(part)) { continue; }
            let current = joints::assembly_parts(state, reflection, previous.root);
            if current.first() == Some(&previous.root) && current.len() == previous.member_count()
                && current.iter().filter(|&&part| bodies.find(part) == Some(id)).count() == members.len() { continue; }
            // Studio 0.747 events/touch-weld-rebuild: each changed assembly ends and
            // restarts its persistent overlaps. GetTouchingParts continues to see them.
            for &part in members {
                if self.touches.has_open(part) {
                    self.reset_part(part);
                    self.changed_parts.push(part);
                }
            }
        }
    }

    pub fn mask_written(&mut self, bodies: &Bodies, affects: impl Fn(InstanceId, InstanceId) -> bool, wake: &mut Vec<super::super::body::BodyId>) {
        if !self.listening() || self.touches.edges.len() == self.touches.free.len() { return; }
        // Studio 0.747 events/filter-mask-contacts: either named singleton end restarts
        // the overlap, even on an identical mask write. Welded ends keep their contacts.
        for (edge, touch) in self.touches.edges.iter_mut().enumerate() {
            if !touch.open { continue; }
            let affected = touch.parts.into_iter().find(|&part| bodies.find(part).is_some_and(|id| {
                let body = &bodies.meta[id];
                body.member_count() == 1 && affects(body.world, part)
            }));
            if let Some(part) = affected {
                touch.restart(&mut self.touches.transitions);
                if !touch.scheduled {
                    touch.scheduled = true;
                    self.touches.check.push(edge);
                }
                self.changed_parts.push(part);
                wake.extend(touch.parts.iter().filter_map(|&part| bodies.find(part)));
            }
        }
        self.changed_parts.sort_unstable();
        self.changed_parts.dedup();
    }

    pub fn woke(&mut self, parts: &[InstanceId]) {
        if self.touches.edges.len() != self.touches.free.len() {
            for &part in parts { self.invalidate(part); }
        }
    }

    #[doc(hidden)]
    pub fn mute_part(&mut self, part: InstanceId) {
        self.reports.mute(part);
        let Some(links) = self.touches.adjacent.get(part.index as usize) else { return };
        for link in links {
            let touch = &mut self.touches.edges[link.edge];
            if touch.parts[link.end] == part {
                touch.reported &= !(1 << link.end);
                touch.can_report = false;
            }
        }
    }

    pub fn sample(&mut self, bodies: &Bodies, broad: &Broad, frame: u64, sample: TouchSample, tick: Option<Substep>) {
        let mut manifold = Manifold::default();
        let parts = |p: &Pair| p.touch_order(bodies).map(|s| s.part);
        for pieces in broad.touch_pairs.chunk_by(|x, y| parts(x) == parts(y)) {
            let first = pieces[0];
            let (a, b) = (&bodies.shapes[first.0], &bodies.shapes[first.1]);
            let [first_part, second_part] = parts(&first);
            // Studio 0.747 joint-welded-contact: direct pivots preserve geometric overlap but suppress the signal.
            if broad.pivots.contains(first_part, second_part) { continue; }
            let can_report = a.can_touch && b.can_touch;
            if !can_report && self.touches.find([first_part, second_part]).is_none() { continue; }
            let sensor = !a.collidable || !b.collidable || !a.allows(b) || broad.exclusions.contains(first_part, second_part);
            // Studio 0.747 welded glider: the 60 Hz body already overlaps on fine ticks
            // 313–315, but the first Touched and contact solve both use tick 316.
            if tick.is_some_and(|t| t.pair(bodies, [a.body, b.body]).is_none()) { continue; }
            let mut depth = f32::NEG_INFINITY;
            let touching = pieces.iter().any(|p| {
                let (a, b) = (&bodies.shapes[p.0], &bodies.shapes[p.1]);
                if !collide::collide(&a.shape, &a.pose, &b.shape, &b.pose, 0.0, &mut manifold) { return false; }
                // At tangency test approach along this piece's normal. The
                // next pair of a compound shape can have a different normal.
                manifold.points[..manifold.len as usize].iter().any(|point| {
                    depth = depth.max(point.depth);
                    point.depth > 0.0 || point.depth == 0.0 && (!sensor || tick.is_some()
                        && (bodies.velocity.linear[b.body] - bodies.velocity.linear[a.body]).dot(manifold.normal) < 0.0)
                })
            });
            let pair = (first_part, second_part);
            if touching {
                // A placement can have no physical start in this callback.
                let sample = if sensor && sample == TouchSample::Published
                    && bodies.velocity.linear[a.body] == bodies.velocity.linear[b.body]
                    && bodies.velocity.spin[a.body] == glam::Vec3::ZERO && bodies.velocity.spin[b.body] == glam::Vec3::ZERO {
                    TouchSample::Start
                } else { sample };
                self.touches.observe(pair, frame, sensor, can_report, sample);
            } else if sensor {
                self.touches.gap(pair, depth, frame, sensor, can_report, sample);
            } else if let Some(step) = tick {
                let Some(edge) = self.touches.find([first_part, second_part]) else { continue };
                let touch = &self.touches.edges[edge];
                if touch.open && solid_gap(bodies, pieces, touch.touching_at_start(frame), step.dt, &mut manifold) {
                    self.touches.gap(pair, depth, frame, false, can_report, TouchSample::Step);
                }
            } else if self.touches.early_end_frame == Some(frame) {
                self.touches.gap(pair, depth, frame, false, can_report, TouchSample::Published);
            }
        }
    }

    pub fn finish(&mut self, state: &mut State, bodies: &Bodies, sleep: &Sleep, schedule: super::super::rows::Schedule) {
        if self.touches.check.is_empty() { return; }
        // An airborne pair can leave the broadphase during a callback
        // without any physical start (first-impact-and-rest). Its exit is
        // observable at the next start, even if that is in the next frame.
        if schedule.count < 4 {
            self.touches.hold_unstepped(state.sched.frame, |parts| {
                let [Some(i), Some(j)] = parts.map(|part| bodies.find(part)) else { return false };
                let moving = if bodies.inv_mass[i] == 0.0 { j } else if bodies.inv_mass[j] == 0.0 { i } else { return false };
                let m = &bodies.meta[moving];
                !m.reframe && !sleep.sleeping(moving)
                    && m.clock().intervals(schedule.first, schedule.count).iter().all(|&(_, n)| n == 0)
            });
        }
        self.touches.finish(state.sched.frame, |part| bodies.find(part).is_some_and(|id| bodies.inv_mass[id] > 0.0 && !sleep.sleeping(id)));
        let Some(names) = self.names else { return };
        let reporting = reports::reporting(state);
        for (began, pair, ends) in self.touches.transitions.drain(..) {
            if reporting { self.reports.found.push((began, pair, ends)); }
            // (a body a player had until now: what it touched goes on)
            let ends = if began { ends & !self.reports.taken_over(pair) } else { ends };
            let limbs = limb_owners(&self.limbs, pair);
            self.deferred_touches |= reports::fire(state, &names, began, pair, ends, limbs, &mut self.spent);
        }
    }
}

#[doc(hidden)]
pub fn signal_created(state: &mut State, part: InstanceId, event: NameId, signal: SignalId) {
    if let Some(scene) = &mut state.physics && scene.events.names.is_some_and(|n| n.begin == event || n.end == event) {
        scene.events.owners.insert(signal, part);
    }
}

/// Studio 0.747, measure-constraints/pair-collision: enabling the constraint on a resting
/// pair releases the moving part. Unrelated pairs in the same scene keep their contacts.
#[derive(Default)]
#[doc(hidden)]
pub struct Exclusions {
    pairs: Vec<PartPair>,
    next: Vec<PartPair>,
}

impl Exclusions {
    pub fn contains(&self, a: InstanceId, b: InstanceId) -> bool {
        !self.pairs.is_empty() && self.pairs.binary_search(&ordered(a, b)).is_ok()
    }

    /// The pair list changes only on a scene edit. Wake the endpoints of edges that
    /// actually changed, including the old endpoint of a retargeted constraint.
    pub fn rebuild(&mut self, state: &mut State, reflection: &Reflection, mut changed: impl FnMut(InstanceId)) {
        let Some(class) = reflection.class_id("NoCollisionConstraint") else { return };
        self.next.clear();
        for constraint in state.dom.instances_of_class(class) {
            let Some((world, [Some(a), Some(b)])) = crate::world::parts::no_collision_ends(state, reflection, constraint) else { continue };
            if a != b && joints::world_root(state, reflection, a) == Some(world) && joints::world_root(state, reflection, b) == Some(world) {
                self.next.push(ordered(a, b));
            }
        }
        self.next.sort_unstable();
        self.next.dedup();
        let mut old = self.pairs.iter().copied().peekable();
        let mut new = self.next.iter().copied().peekable();
        loop {
            let (a, b) = match (old.peek(), new.peek()) {
                (Some(a), Some(b)) if a == b => { old.next(); new.next(); continue; }
                (Some(a), Some(b)) if a < b => old.next(),
                (_, Some(_)) => new.next(),
                (Some(_), None) => old.next(),
                (None, None) => break,
            }.expect("a changed edge");
            changed(a);
            changed(b);
        }
        std::mem::swap(&mut self.pairs, &mut self.next);
    }
}
