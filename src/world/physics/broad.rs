use std::cell::RefCell;
use glam::Vec3;
use super::{body::{Bodies, BodyId, Collider, FloorGeometry}, events::Exclusions, parallel, sleep::Sleep};

#[doc(hidden)]
pub use r_engine_solver::world::physics::broad::in_solver;
use in_solver::{BroadChunk, MovingGeometry, NONE, Proxy};
#[doc(hidden)]
pub use in_solver::{Bounds, Node, Pair, Tree};

/// A sensor may run between insertion into the Workspace and construction
/// of its assembly. In that interval only already published geometry exists.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub enum GeometryOwner {
    Body(BodyId),
    World(crate::InstanceId),
}

impl From<BodyId> for GeometryOwner {
    fn from(id: BodyId) -> Self { Self::Body(id) }
}

impl GeometryOwner {
    fn accepts(self, bodies: &Bodies, body: BodyId) -> bool {
        match self {
            Self::Body(owner) => body != owner && bodies.meta[body].world == bodies.meta[owner].world,
            Self::World(world) => bodies.meta[body].world == world,
        }
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Broad {
    #[doc(hidden)]
    pub pivots: super::constraints::PivotPairs,
    #[doc(hidden)]
    pub exclusions: Exclusions,
    fixed: Tree,
    resting: Tree,
    moving_geometry: RefCell<MovingGeometry>,
    active: Vec<Proxy>,
    listed: Vec<bool>,
    swept: Vec<(u64, Bounds)>,
    epoch: u64,
    scratch: Vec<Proxy>,
    chunks: Vec<BroadChunk>,
    #[doc(hidden)]
    pub last_chunks: usize,
    #[doc(hidden)]
    pub pairs: Vec<Pair>,
    /// A projected encounter with a sleeping body, before a common
    /// simulation start can see the shapes touching.
    #[doc(hidden)]
    pub deferred: Vec<Pair>,
    /// Solid pairs between the two parts of an enabled pivot. They get no contact rows and no Touched, but their
    /// overlap still counts where a contact pair's would: the stepping rate and the bodies' near state. Studio 0.747
    /// steps the hinged links of chain-start-collidable at 240 Hz from f2, as a touching pair; without them, 60 Hz.
    #[doc(hidden)]
    pub held: Vec<Pair>,
    #[doc(hidden)]
    pub touch_pairs: Vec<Pair>,
    #[doc(hidden)]
    pub wake: Vec<BodyId>,
}

struct PairFilter<'a> {
    bodies: &'a Bodies,
    exclusions: &'a Exclusions,
    pivots: &'a super::constraints::PivotPairs,
    respect_touch_groups: bool,
}

impl PairFilter<'_> {
    #[inline]
    fn collect<const WATCHED: bool>(&self, a: usize, b: usize, solids: &mut Vec<Pair>, held: &mut Vec<Pair>, touches: &mut Vec<Pair>) -> bool {
        let (sa, sb) = (&self.bodies.shapes[a], &self.bodies.shapes[b]);
        if sa.body == sb.body || self.bodies.meta[sa.body].world != self.bodies.meta[sb.body].world { return false; }
        let pair = Pair(a.min(b), a.max(b));
        let groups = sa.allows(sb);
        if WATCHED && (sa.interested || sb.interested) && (groups || !self.respect_touch_groups) {
            touches.push(pair);
        }
        if !sa.collidable || !sb.collidable || !groups || self.exclusions.contains(sa.part, sb.part) { return false; }
        if self.pivots.contains(sa.part, sb.part) {
            held.push(pair);
            return false;
        }
        solids.push(pair);
        true
    }
}

impl Broad {
    pub fn isolated(&self, region: Bounds, floor: usize) -> bool {
        let mut supported = false;
        let mut clear = true;
        self.fixed.overlaps(region, |index| {
            if index == floor { supported = true; } else { clear = false; }
        });
        self.resting.overlaps(region, |_| clear = false);
        self.moving_geometry.borrow().mesh_floors.overlaps(region, |_| clear = false);
        clear && supported
    }

    /// [`Self::isolated`], but for fixed pieces `allowed` accepts.
    pub fn isolated_on(&self, bodies: &Bodies, region: Bounds, floor: usize, allowed: impl Fn(&Collider) -> bool) -> bool {
        let mut supported = false;
        let mut clear = true;
        self.fixed.overlaps(region, |index| {
            if index == floor { supported = true; } else if clear { clear = allowed(&bodies.shapes[index]); }
        });
        self.resting.overlaps(region, |_| clear = false);
        self.moving_geometry.borrow().mesh_floors.overlaps(region, |_| clear = false);
        clear && supported
    }

    pub fn prepare_geometry(&self, bodies: &Bodies) { self.moving_geometry.borrow_mut().prepare(bodies); }

    pub fn geometry_bounds(&self, bodies: &Bodies, owner: BodyId) -> Option<(Vec3, Vec3)> {
        let moving = self.moving_geometry.borrow();
        if let Some(&(stamp, bounds)) = moving.bodies.get(owner) && stamp != 0 && stamp == moving.epoch {
            return Some((bounds.lo, bounds.hi));
        }
        bodies.meta[owner].shapes.clone().filter(|&i| bodies.shapes[i].collidable).map(|i| Bounds::of(&bodies.shapes[i]))
            .reduce(Bounds::join).map(|bounds| (bounds.lo, bounds.hi))
    }

    pub fn collider_bounds(piece: &Collider) -> (Vec3, Vec3) {
        let bounds = Bounds::of(piece);
        (bounds.lo, bounds.hi)
    }

    pub fn visit_geometry(&self, bodies: &Bodies, owner: impl Into<GeometryOwner>, lo: Vec3, hi: Vec3, mut visit: impl FnMut(&Collider)) {
        let owner = owner.into();
        let bounds = Bounds { lo, hi };
        let mut found = |index: usize| {
            let shape = &bodies.shapes[index];
            if shape.collidable && owner.accepts(bodies, shape.body) { visit(shape); }
        };
        self.fixed.overlaps(bounds, &mut found);
        self.resting.overlaps(bounds, &mut found);
        let moving = self.moving_geometry.borrow();
        moving.tree.overlaps(bounds, |slot| found(moving.slots[slot]));
    }

    pub fn visit_floor_geometry(&self, bodies: &Bodies, owner: impl Into<GeometryOwner>, lo: Vec3, hi: Vec3, mut visit: impl FnMut(&Collider)) {
        let owner = owner.into();
        if self.moving_geometry.borrow().mesh_floors.root == NONE {
            self.visit_geometry(bodies, owner, lo, hi, visit);
            return;
        }
        self.visit_geometry(bodies, owner, lo, hi, |piece| {
            if !matches!(piece.floor_geometry, FloorGeometry::Mesh(_)) { visit(piece); }
        });
        self.moving_geometry.borrow().mesh_floors.overlaps(Bounds { lo, hi }, |index| {
            let piece = &bodies.shapes[index];
            if piece.collidable && bodies.live(piece.body) && owner.accepts(bodies, piece.body) {
                visit(piece);
            }
        });
    }

    pub fn topology(&mut self, bodies: &Bodies) {
        self.moving_geometry.get_mut().membership_changed = true;
        self.active.clear();
        self.listed.clear();
        self.listed.resize(bodies.shapes.len(), false);
        self.swept.clear();
        self.swept.resize(bodies.shapes.len(), (0, Bounds::default()));
        self.epoch = 1;
        self.scratch.clear();
        for (slot, shape) in bodies.shapes.iter().enumerate() {
            if bodies.inv_mass[shape.body] != 0.0 || !bodies.live(shape.body) { continue; }
            let bounds = Bounds::of(shape);
            if bounds.finite() { self.scratch.push(Proxy { slot, bounds }); }
        }
        self.fixed.build(&mut self.scratch);
        self.scratch.clear();
        for (slot, piece) in bodies.shapes.iter().enumerate() {
            if let Some(bounds) = Bounds::mesh_floor(bodies, piece) { self.scratch.push(Proxy { slot, bounds }); }
        }
        self.moving_geometry.get_mut().mesh_floors.build(&mut self.scratch);
    }

    pub fn fixed_body(&mut self, bodies: &Bodies, body: BodyId) {
        if bodies.inv_mass[body] != 0.0 { self.moving_geometry.get_mut().membership_changed = true; }
        for index in bodies.meta[body].shapes.clone() {
            let mesh_floors = &mut self.moving_geometry.get_mut().mesh_floors;
            if let Some(bounds) = Bounds::mesh_floor(bodies, &bodies.shapes[index]) { mesh_floors.set(index, bounds); }
            else { mesh_floors.remove(index); }
            let bounds = Bounds::of(&bodies.shapes[index]);
            if bodies.inv_mass[body] == 0.0 && bodies.meta[body].valid && bounds.finite() {
                self.fixed.set(index, bounds);
            } else {
                self.fixed.remove(index);
            }
        }
    }

    pub fn sleeping_changed(&mut self, bodies: &Bodies, sleep: &mut Sleep) {
        self.moving_geometry.get_mut().membership_changed |= !sleep.changed.is_empty();
        for i in 0..sleep.changed.len() {
            let id = sleep.changed[i];
            for index in bodies.meta[id].shapes.clone() {
                if let Some(sharp) = Bounds::mesh_floor(bodies, &bodies.shapes[index]) {
                    self.moving_geometry.get_mut().mesh_floors.set(index, sharp);
                }
                let bounds = Bounds::of(&bodies.shapes[index]);
                if sleep.sleeping(id) && bodies.live(id) && bounds.finite() { self.resting.set(index, bounds); }
                else { self.resting.remove(index); }
            }
        }
        sleep.changed.clear();
    }

    pub fn remove(&mut self, shapes: std::ops::Range<usize>) {
        self.moving_geometry.get_mut().membership_changed = true;
        for index in shapes {
            self.fixed.remove(index);
            self.resting.remove(index);
            self.moving_geometry.get_mut().mesh_floors.remove(index);
        }
    }

    pub fn reserve(&mut self, count: usize) {
        if self.swept.len() < count {
            self.swept.resize(count, (0, Bounds::default()));
            self.listed.resize(count, false);
        }
    }

    #[inline]
    pub fn wake_neighbours(&mut self, bodies: &Bodies, body: BodyId) {
        self.wake_at(bodies, bodies, body);
    }

    /// The parts of what sleeps where the shapes of `body` are, CanCollide or not, each once a shape
    pub fn resting_parts(&self, bodies: &Bodies, body: BodyId, mut found: impl FnMut(crate::InstanceId)) {
        let m = &bodies.meta[body];
        for shape in &bodies.shapes[m.shapes.clone()] {
            self.resting.overlaps(Bounds::of(shape).swept(Vec3::ZERO, 0.05), |index| {
                let other = &bodies.shapes[index];
                if bodies.meta[other.body].world == m.world { found(other.part); }
            });
        }
    }

    pub fn has_resting_shapes(&self) -> bool { self.resting.root != NONE }

    /// Whether any resting sleeping shape overlaps any shape of `body` (padded by wake_at's 0.05).
    pub fn has_resting_overlap(&self, bodies: &Bodies, body: BodyId) -> bool {
        if !self.has_resting_shapes() { return false; }
        let m = &bodies.meta[body];
        let mut hit = false;
        for shape in &bodies.shapes[m.shapes.clone()] {
            if !shape.collidable { continue; }
            let bounds = Bounds::of(shape).swept(Vec3::ZERO, 0.05);
            self.resting.overlaps(bounds, |slot| {
                let other = &bodies.shapes[slot];
                if other.collidable && bodies.meta[other.body].world == m.world {
                    hit = true;
                }
            });
            if hit { return true; }
        }
        false
    }

    /// A transmitter changed on a resting part. The ordinary sweep covers every
    /// awake partner. Only this part looks up its fixed and sleeping neighbours.
    pub fn changed_touches(&mut self, bodies: &Bodies, sleep: &Sleep, parts: &[crate::InstanceId], groups: Option<bool>) {
        self.touch_pairs.clear();
        let Some(respect_groups) = groups else { return };
        for &part in parts {
            let Some((_, body, index)) = bodies.slot(part) else { continue };
            let fixed = bodies.inv_mass[body] == 0.0;
            if !fixed && !sleep.sleeping(body) { continue; }
            for own in bodies.part_shapes[index].clone() {
                let a = &bodies.shapes[own];
                let bounds = Bounds::of(a);
                let mut visit = |other: usize| {
                    let b = &bodies.shapes[other];
                    if a.body != b.body && bodies.meta[body].world == bodies.meta[b.body].world
                        && (a.interested || b.interested) && (!respect_groups || a.allows(b)) {
                        self.touch_pairs.push(Pair(own.min(other), own.max(other)));
                    }
                };
                if !fixed { self.fixed.overlaps(bounds, &mut visit); }
                self.resting.overlaps(bounds, visit);
            }
        }
        self.touch_pairs.sort_unstable_by_key(|p| p.touch_key(bodies));
    }

    pub fn wake_at(&mut self, resting: &Bodies, scene: &Bodies, body: BodyId) {
        let m = &scene.meta[body];
        for shape in &scene.shapes[m.shapes.clone()] {
            let bounds = Bounds::of(shape).swept(Vec3::ZERO, 0.05);
            self.resting.overlaps(bounds, |index| {
                let other = &resting.shapes[index];
                if shape.collidable && other.collidable && resting.meta[other.body].world == m.world
                    && shape.allows(other) && !self.exclusions.contains(shape.part, other.part) && !self.pivots.contains(shape.part, other.part) {
                    self.wake.push(other.body);
                }
            });
        }
    }

    /// An impulse or positional correction can carry a shape beyond the free-flight sweep made at the frame boundary.
    pub fn escaped(&self, bodies: &Bodies, id: BodyId, h: f32, g: Vec3) -> bool {
        let delta = (bodies.velocity.linear[id] + g * h) * h;
        bodies.meta[id].shapes.clone().any(|i| {
            let (epoch, swept) = self.swept[i];
            epoch != self.epoch || !swept.contains(Bounds::of(&bodies.shapes[i]).swept(delta, 0.0))
        })
    }

    /// How far a body goes in `dt` and how much further its turn takes any of its shapes: with `gravity` from its velocity now, else as
    /// predicted. None for one that meets nothing.
    pub fn motion(bodies: &Bodies, id: BodyId, dt: f32, gravity: Option<Vec3>) -> Option<(Vec3, f32)> {
        let meta = &bodies.meta[id];
        if !meta.valid || meta.held || meta.shapes.is_empty() { return None; }
        let (moved, spin) = match gravity {
            Some(g) => ((bodies.velocity.linear[id] + g * dt) * dt, bodies.velocity.spin[id]),
            None => (meta.predicted.moved, meta.predicted.omega),
        };
        // Rotation leaves a sphere centred at its assembly origin unchanged.
        // Including its surface speed here creates contacts up to a whole
        // rolling interval in front of the ball (marble-release-line).
        let turn = if matches!(meta.flight_shape, super::FlightShape::Ball { .. }) {
            0.0
        } else { meta.radius * (spin.length() * dt).min(2.0) };
        Some((moved, turn))
    }

    pub fn find(&mut self, bodies: &Bodies, dt: f32, margin: f32, gravity: Option<Vec3>, touch_groups: Option<bool>) {
        self.epoch += 1;
        for &id in &bodies.awake {
            let meta = &bodies.meta[id];
            let Some((moved, rotation)) = Self::motion(bodies, id, dt, gravity) else { continue };
            let margin = margin + rotation;
            for index in meta.shapes.clone() {
                let shape = &bodies.shapes[index];
                let bounds = Bounds::of(shape).swept(moved, margin);
                if !bounds.finite() { continue; }
                if !self.listed[index] { self.active.push(Proxy { slot: index, bounds }); self.listed[index] = true; }
                self.swept[index] = (self.epoch, bounds);
            }
        }
        self.active.retain_mut(|proxy| {
            let (seen, bounds) = self.swept[proxy.slot];
            proxy.bounds = bounds;
            if seen != self.epoch { self.listed[proxy.slot] = false; }
            seen == self.epoch
        });
        // Repair the prior sweep order in place. A bulk teleport or a new scene falls back to n log n.
        let compare = |a: &Proxy, b: &Proxy| a.bounds.lo.x.total_cmp(&b.bounds.lo.x).then(a.slot.cmp(&b.slot));
        let mut budget = self.active.len().saturating_mul(4);
        for i in 1..self.active.len() {
            let mut j = i;
            while j > 0 && compare(&self.active[j], &self.active[j - 1]).is_lt() && budget > 0 {
                self.active.swap(j, j - 1);
                budget -= 1;
                j -= 1;
            }
            if budget == 0 { self.active.sort_unstable_by(compare); break; }
        }
        if let Some(respect_groups) = touch_groups {
            self.collect_pairs::<true>(bodies, respect_groups);
        } else {
            self.collect_pairs::<false>(bodies, false);
        }
    }

    // Choose once per sweep so unwatched worlds never read either collider's touch flags.
    fn collect_pairs<const WATCHED: bool>(&mut self, bodies: &Bodies, respect_groups: bool) {
        self.pairs.clear();
        self.deferred.clear();
        self.held.clear();
        self.touch_pairs.clear();
        self.wake.clear();
        let active_len = self.active.len();
        let plan = if active_len >= parallel::BROAD_MIN_ACTIVE {
            let max_workers = parallel::active_workers();
            if max_workers >= 2 {
                parallel::plan_broadphase(self.estimate_find_work(), active_len, max_workers)
            } else {
                parallel::ChunkPlan { workers: 1, chunks: 1 }
            }
        } else {
            parallel::ChunkPlan { workers: 1, chunks: 1 }
        };
        if crate::testing::on() { self.last_chunks = 0; }
        if plan.workers >= 2 {
            self.find_parallel::<WATCHED>(bodies, plan, respect_groups);
        } else {
            let filter = PairFilter { bodies, exclusions: &self.exclusions, pivots: &self.pivots, respect_touch_groups: respect_groups };
            let mut pair = |a, b| filter.collect::<WATCHED>(a, b, &mut self.pairs, &mut self.held, &mut self.touch_pairs);
            for (i, a) in self.active.iter().enumerate() {
                self.fixed.overlaps(a.bounds, |index| { pair(a.slot, index); });
                self.resting.overlaps(a.bounds, |index| {
                    if pair(a.slot, index) { self.wake.push(bodies.shapes[index].body); }
                });
                for b in &self.active[i + 1..] {
                    if b.bounds.lo.x > a.bounds.hi.x { break; }
                    if a.bounds.overlaps(b.bounds) { pair(a.slot, b.slot); }
                }
            }
        }
        self.pairs.sort_unstable();
        self.held.sort_unstable();
        if WATCHED { self.touch_pairs.sort_unstable_by_key(|p| p.touch_key(bodies)); }
    }

    #[inline(never)]
    fn estimate_find_work(&self) -> usize {
        let n = self.active.len();
        if n == 0 { return 0; }
        let samples = 8.min(n);
        let mut sweep_sum = 0usize;
        for s in 0..samples {
            let i = s * n / samples;
            let hi_x = self.active[i].bounds.hi.x;
            let mut count = 0usize;
            for b in &self.active[i + 1..] {
                if b.bounds.lo.x > hi_x { break; }
                count += 1;
                if count >= 256 { break; }
            }
            sweep_sum += count;
        }
        let avg_sweep = sweep_sum / samples;
        let fixed_cost = if self.fixed.nodes.len() > 1 { self.fixed.nodes.len().ilog2() as usize * 2 } else { 1 };
        let resting_cost = if self.resting.nodes.len() > 1 { self.resting.nodes.len().ilog2() as usize * 2 } else { 0 };
        n.saturating_mul(avg_sweep + fixed_cost + resting_cost)
    }

    #[inline(never)]
    fn find_parallel<const WATCHED: bool>(&mut self, bodies: &Bodies, plan: parallel::ChunkPlan, respect_groups: bool) {
        let n = self.active.len();
        let chunk_count = plan.chunks.min(parallel::MAX_CHUNKS).min(n);
        if self.chunks.len() < chunk_count {
            self.chunks.resize_with(chunk_count, BroadChunk::default);
        }
        let fixed = &self.fixed;
        let resting = &self.resting;
        let active = &self.active;
        let chunks = &mut self.chunks[..chunk_count];
        let filter = PairFilter { bodies, exclusions: &self.exclusions, pivots: &self.pivots, respect_touch_groups: respect_groups };
        parallel::par_for_each_mut(chunks, plan.workers, |c, chunk| {
            chunk.pairs.clear();
            chunk.held.clear();
            if WATCHED { chunk.touch_pairs.clear(); }
            chunk.wake.clear();
            let start = c * n / chunk_count;
            let end = (c + 1) * n / chunk_count;
            let mut push_pair = |a, b| filter.collect::<WATCHED>(a, b, &mut chunk.pairs, &mut chunk.held, &mut chunk.touch_pairs);
            for (offset, a) in active[start..end].iter().enumerate() {
                let i = start + offset;
                fixed.overlaps(a.bounds, |index| { push_pair(a.slot, index); });
                resting.overlaps(a.bounds, |index| {
                    if push_pair(a.slot, index) { chunk.wake.push(bodies.shapes[index].body); }
                });
                for b in &active[i + 1..] {
                    if b.bounds.lo.x > a.bounds.hi.x { break; }
                    if a.bounds.overlaps(b.bounds) { push_pair(a.slot, b.slot); }
                }
            }
        });
        for chunk in &mut self.chunks[..chunk_count] {
            self.pairs.extend_from_slice(&chunk.pairs);
            self.held.extend_from_slice(&chunk.held);
            if WATCHED { self.touch_pairs.extend_from_slice(&chunk.touch_pairs); }
            self.wake.extend_from_slice(&chunk.wake);
        }
        if crate::testing::on() { self.last_chunks = chunk_count; }
    }
}
