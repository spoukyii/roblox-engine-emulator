//! One scalar velocity constraint. Body indices address the current assembly layout.
//! The projected impulse is in mass * studs/s for a point row and torque * seconds for an angular row.
use std::cell::Cell;
use glam::Vec3;
use crate::InstanceId;
use super::body::Bodies;
pub use super::body::{BodyId, Collider};


#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BodyChangeKind { Added, Removed, Changed, Woke, Slept }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BodyChange {
    pub body: BodyId,
    pub root: InstanceId,
    pub kind: BodyChangeKind,
}

#[derive(Clone, Copy, Debug)]
pub struct Cadence {
    /// Simulated seconds per physical island step.
    pub dt: f32,
    /// Physical steps whose first numeric slice occurs in this scheduler frame.
    pub steps: usize,
    pub first_slice: bool,
}

#[derive(Clone, Copy)]
pub struct Connection {
    pub owner: InstanceId,
    pub bodies: [BodyId; 2],
}

/// The world's 240 Hz grid. A callback can start a coarse step that ends after the callback.
#[doc(hidden)]
pub struct FineClock {
    #[doc(hidden)]
    pub frame_first: usize,
    #[doc(hidden)]
    pub next: usize,
    #[doc(hidden)]
    pub first_slots: Option<usize>,
    #[doc(hidden)]
    pub measured_birth: Option<u8>,
    #[doc(hidden)]
    pub phase_override: Option<u8>,
    #[doc(hidden)]
    pub origin: u8,
    remainder: f64,
}

impl FineClock {
    pub fn new(phase_override: Option<u8>, measured_birth: Option<u8>) -> Self {
        let origin = phase_override.unwrap_or_else(|| match measured_birth {
            Some(ticks @ 5..=7) => (8 - ticks) & 3,
            _ => 0,
        });
        Self { frame_first: usize::from(origin), next: usize::from(origin), first_slots: None, measured_birth, phase_override, origin, remainder: 0.0 }
    }

    /// `pairs`: the frame ends on a whole pair of ticks, and one left over waits for the next frame.
    pub fn increment(&mut self, delta: f64, fixed: bool, pairs: bool) -> Schedule {
        // Keep the signed remainder if an observed short first callback deferred some fine ticks,
        // or a longer one used ticks in advance. Measured frame times already contain their catch-up.
        let elapsed = self.remainder + delta * 240.0;
        let ordinary = (elapsed + 1e-8).floor() as usize;
        let count = match (self.first_slots, fixed, self.measured_birth) {
            (None, false, Some(ticks)) => {
                let observed = usize::from(ticks);
                let prefix = 4 - usize::from(self.origin);
                // One coarse start can account for up to four effective fine ticks on the
                // witness. Preserve the observed callback duration wherever it fits that start.
                if observed > prefix && (observed - prefix).is_multiple_of(4) {
                    ordinary.clamp(observed - 3, observed)
                } else { observed }
            }
            _ if pairs && ordinary > 0 && !self.next.wrapping_add(ordinary).is_multiple_of(2) => ordinary - 1,
            _ => ordinary,
        };
        let schedule = Schedule { first: self.next, count, slice: 0, frame_dt: delta as f32 };
        self.frame_first = schedule.first;
        self.first_slots.get_or_insert(count);
        self.remainder = elapsed - count as f64;
        self.next = self.next.wrapping_add(count);
        schedule
    }

    /// The next ordinary 60 Hz boundary after the DGT observed when the body entered the world.
    pub fn birth_prefix(game_time: Option<f64>, tick: usize) -> usize {
        let residue = match game_time.map(|seconds| seconds * 240.0) {
            Some(ticks) if ticks.is_finite() => ticks.round().rem_euclid(4.0) as usize,
            _ => tick & 3,
        };
        4 - residue
    }
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Schedule {
    #[doc(hidden)]
    pub first: usize,
    #[doc(hidden)]
    pub count: usize,
    #[doc(hidden)]
    pub slice: usize,
    #[doc(hidden)]
    pub frame_dt: f32,
}

/// A measured initial rate ends on this fine tick. Subsequent steps keep its phase.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
#[doc(hidden)]
pub struct RateChange {
    #[doc(hidden)]
    pub tick: usize,
    #[doc(hidden)]
    pub before: usize,
}

impl RateChange {
    /// Holds the fine rate until the first coarse start at least 60 slots away, on the body's own grid. Asked again during
    /// the hold, it keeps its original deadline.
    pub fn hold_fine(first: usize, previous: Option<Self>) -> Self {
        Self::hold(first, previous, 1)
    }

    /// A velocity write starts work in the current slot. Select the coarsest rate
    /// containing that slot on the assembly's grid (Studio 0.751, events/touch-interest).
    pub fn aligned_start(first: usize, previous: Option<Self>) -> Option<Self> {
        let phase = previous.map_or(0, |change| change.tick);
        match first.wrapping_sub(phase) & 3 {
            0 => previous,
            2 => Some(Self::hold(first, previous, 2)),
            _ => Some(Self::hold_fine(first, previous)),
        }
    }

    fn hold(first: usize, previous: Option<Self>, before: usize) -> Self {
        if let Some(change) = previous && change.before <= before && first < change.tick {
            return change;
        }
        let earliest = first.saturating_add(60);
        let phase = previous.map_or(0, |change| change.tick);
        Self { tick: earliest.saturating_add(phase.wrapping_sub(earliest) & 3), before }
    }
}

/// The assembly's normal stride and any measured change of physical rate.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Clock {
    #[doc(hidden)]
    pub stride: usize,
    #[doc(hidden)]
    pub rate_change: Option<RateChange>,
}

impl Clock {
    pub fn new(stride: usize, rate_change: Option<RateChange>) -> Self {
        Self { stride, rate_change }
    }

    fn phase(self) -> usize { self.rate_change.map_or(0, |change| change.tick) }

    pub fn stride_at(self, tick: usize) -> usize {
        self.rate_change.filter(|change| tick < change.tick).map_or(self.stride, |change| self.stride.min(change.before))
    }

    #[inline]
    pub fn starting(self, tick: usize) -> Option<usize> {
        let stride = self.stride_at(tick);
        (tick.wrapping_sub(self.phase()) & (stride - 1) == 0).then_some(stride)
    }

    /// A body launched on the half grid can take one half step before its first coarse boundary.
    pub fn flight_start(self, tick: usize, early_half_step: bool, previous: usize) -> Option<usize> {
        if early_half_step && let Some(change) = self.rate_change
            && change.before == 1 && tick < change.tick && change.tick - tick <= 2 {
            return (self.stride == 1 || change.tick - tick == 2).then_some(self.stride.min(2));
        }
        // An upward flight can slow through a boundary before the next coarser slot.
        // Keep the old grade until that slot rather than skipping part of the ascent.
        self.starting(tick).or_else(|| {
            (previous < self.stride && tick.wrapping_sub(self.phase()).is_multiple_of(previous)).then_some(previous)
        })
    }

    /// Physical widths and counts in time order.
    pub fn intervals(self, first: usize, count: usize) -> [(usize, usize); 2] {
        let phase = self.phase();
        let before = phase.saturating_sub(first).min(count);
        let starts = |start: usize, length: usize, stride: usize| {
            let offset = phase.wrapping_sub(start) & (stride - 1);
            length.saturating_sub(offset).div_ceil(stride)
        };
        let early = self.rate_change.map_or(self.stride, |change| self.stride.min(change.before));
        [(early, starts(first, before, early)), (self.stride, starts(first + before, count - before, self.stride))]
    }

    #[inline]
    #[doc(hidden)]
    pub fn emission_mask(self, frame: Schedule) -> u8 {
        let phase = self.phase();
        let mask = |stride| match stride { 1 => 0b1111, 2 => 0b0101 << (phase & 1), _ => 1 << (phase & 3) };
        let mut result = mask(self.stride);
        if let Some(change) = self.rate_change && frame.first < change.tick { result |= mask(change.before); }
        result
    }
}

impl Schedule {
    #[doc(hidden)]
    pub fn starts_translation_pair(self, rate_change: Option<RateChange>) -> bool {
        let clock = Clock::new(2, rate_change);
        self.slice + 1 < self.count && clock.starting(self.first + self.slice) == Some(2)
    }

    pub fn idle_starts(self, fixed: bool) -> WorldStarts {
        WorldStarts { first: self.first, ends: if fixed { [self.count; 4] } else { [self.count, 0, 0, 0] } }
    }

    #[doc(hidden)]
    pub fn cadence(self, clock: Clock) -> Cadence {
        let tick = self.first + self.slice;
        let intervals = clock.intervals(self.first, self.count);
        Cadence { dt: clock.stride_at(tick) as f32 / 240.0, steps: intervals.iter().map(|(_, count)| count).sum(),
            first_slice: self.slice < self.count && clock.starting(tick).is_some() }
    }
}

/// Change in world-space velocity from script impulses accepted in the first physical interval.
#[derive(Clone, Copy, Debug)]
pub struct IncomingImpulse {
    /// First simulation tick of this input sample. Stable across all emissions that share it.
    pub start_tick: usize,
    pub linear_delta: Vec3,
    pub angular_delta: Vec3,
    pub dt: f32,
}

#[doc(hidden)]
pub struct DriveSample {
    body: BodyId,
    root: InstanceId,
    #[doc(hidden)]
    pub tick: usize,
    #[doc(hidden)]
    pub stride: usize,
    window: usize,
    anchored_support: bool,
    #[doc(hidden)]
    pub delta: (Vec3, Vec3),
}

impl DriveSample {
    fn set_clock(&mut self, clock: Clock) {
        for offset in 0..4 {
            if let Some(stride) = clock.starting(self.tick.wrapping_add(offset)) {
                self.stride = stride;
                self.window = offset + stride;
                return;
            }
        }
        unreachable!("a physical interval starts within four fine ticks");
    }

    fn covers(&self, tick: usize) -> bool { tick.wrapping_sub(self.tick) < self.window }
}

#[derive(Default)]
#[doc(hidden)]
pub struct DriveSamples {
    by_body: Vec<usize>,
    active: Vec<DriveSample>,
}

impl DriveSamples {
    pub fn is_empty(&self) -> bool { self.active.is_empty() }

    fn remove(&mut self, index: usize) {
        let removed = self.active.swap_remove(index);
        self.by_body[removed.body] = usize::MAX;
        if let Some(moved) = self.active.get(index) { self.by_body[moved.body] = index; }
    }

    pub fn discard(&mut self, body: BodyId) {
        if let Some(&index) = self.by_body.get(body) && index != usize::MAX { self.remove(index); }
    }

    pub fn expire(&mut self, tick: usize) {
        let mut i = 0;
        while i < self.active.len() {
            if self.active[i].covers(tick) { i += 1; continue; }
            self.remove(i);
        }
    }

    #[doc(hidden)]
    pub fn sample(&self, id: BodyId, root: InstanceId, tick: usize) -> Option<&DriveSample> {
        let sample = self.active.get(*self.by_body.get(id)?)?;
        (sample.root == root && sample.covers(tick)).then_some(sample)
    }

    /// Restitution samples motion before a script impulse on the first physical solve. A
    /// contact reached on a later interval sees the full velocity from the earlier impulse.
    #[doc(hidden)]
    pub fn at_physical_start(&self, body: BodyId, root: InstanceId, tick: usize) -> Option<(Vec3, Vec3)> {
        if self.active.is_empty() { return None; }
        let sample = self.sample(body, root, tick)?;
        (tick.wrapping_sub(sample.tick) == sample.window - sample.stride).then_some(sample.delta)
    }

    pub fn record(&mut self, body: BodyId, root: InstanceId, tick: usize, clock: Clock, delta: (Vec3, Vec3)) {
        if self.by_body.len() <= body { self.by_body.resize(body + 1, usize::MAX); }
        let entry = self.by_body[body];
        let mut next = DriveSample { body, root, tick, stride: 1, window: 1, anchored_support: false, delta };
        next.set_clock(clock);
        if let Some(old) = self.active.get_mut(entry) {
            if old.root == root && old.covers(tick) {
                old.delta.0 += delta.0;
                old.delta.1 += delta.1;
            } else { *old = next; }
        } else {
            self.by_body[body] = self.active.len();
            self.active.push(next);
        }
    }

    pub fn anchored_support(&mut self, body: BodyId, tick: usize) {
        if let Some(sample) = self.by_body.get(body).and_then(|&i| self.active.get_mut(i))
            && sample.tick == tick { sample.anchored_support = true; }
    }

    pub fn select(&mut self, assemblies: &[super::body::Assembly], tick: usize) {
        for sample in &mut self.active {
            if sample.tick == tick && assemblies[sample.body].root == sample.root {
                // Impulse-transfer holds out the delta for two fine ticks on an anchored
                // support and one on a mobile plate of either measured mass.
                let clock = if sample.anchored_support { Clock::new(2, None) } else { assemblies[sample.body].clock() };
                sample.set_clock(clock);
            }
        }
    }
}

/// Numeric slice indices on which at least one physical island starts a step in this frame.
#[derive(Clone, Copy, Debug)]
pub struct WorldStarts {
    #[doc(hidden)]
    pub first: usize,
    // Each residue contributes a prefix.
    #[doc(hidden)]
    pub ends: [usize; 4],
}

impl WorldStarts {
    pub fn contains(self, slice: usize) -> bool {
        let residue = self.first.wrapping_add(slice) & 3;
        slice < self.ends[residue]
    }

    pub fn iter(self) -> impl ExactSizeIterator<Item = usize> {
        let mut next = 0;
        (0..self.count()).map(move |_| {
            while !self.contains(next) { next += 1; }
            let slice = next;
            next += 1;
            slice
        })
    }

    pub fn count(self) -> usize {
        self.ends.into_iter().enumerate().map(|(residue, end)| {
            let offset = residue.wrapping_sub(self.first) & 3;
            end.saturating_sub(offset).div_ceil(4)
        }).sum()
    }

    #[doc(hidden)]
    pub fn include(&mut self, clock: Clock, slices: usize) {
        let phase = clock.phase();
        for (residue, end) in self.ends.iter_mut().enumerate() {
            let from_phase = residue.wrapping_sub(phase);
            if from_phase & (clock.stride - 1) == 0 { *end = slices; continue; }
            if let Some(change) = clock.rate_change && from_phase & (change.before - 1) == 0 {
                *end = (*end).max(change.tick.saturating_sub(self.first).min(slices));
            }
        }
    }
}

/// Shared by the sources on the simulation thread. Worlds without clock consumers never walk the awake list here.
#[derive(Default)]
#[doc(hidden)]
pub struct WorldClock {
    #[doc(hidden)]
    pub fixed: Cell<bool>,
    cached: Cell<Option<WorldStarts>>,
}

impl WorldClock {
    pub fn reset(&self, fixed: bool) {
        self.fixed.set(fixed);
        self.cached.set(None);
    }

    pub fn starts(&self, bodies: &Bodies, schedule: Schedule) -> WorldStarts {
        if self.fixed.get() || bodies.awake.is_empty() { return schedule.idle_starts(self.fixed.get()); }
        if let Some(starts) = self.cached.get() { return starts; }
        let mut starts = WorldStarts { first: schedule.first, ends: [0; 4] };
        let mut has_clock = false;
        for &id in &bodies.awake {
            let body = &bodies.meta[id];
            if !body.prepared || body.held { continue; }
            has_clock = true;
            starts.include(body.clock(), schedule.count);
            if starts.ends == [schedule.count; 4] { break; }
        }
        if !has_clock { starts = schedule.idle_starts(false); }
        self.cached.set(Some(starts));
        starts
    }
}

#[derive(Clone, Copy, Default)]
pub struct Jacobian {
    pub linear: Vec3,
    pub angular: Vec3,
}

#[derive(Clone, Copy)]
pub struct Row {
    pub bodies: [BodyId; 2],
    /// Stable source ownership. Equality rows that share a dynamic endpoint still solve together.
    pub mechanism: Option<InstanceId>,
    /// Compliance as a fraction of this row's inverse effective mass. Zero selects a rigid constraint.
    pub compliance: f32,
    pub jacobian: [Jacobian; 2],
    pub target: f32,
    /// Optional target in the independent pose solve, in studs/s or radians/s.
    pub position_target: Option<f32>,
    pub(super) joint_pose_mass: bool,
    pub(super) midpoint_axis: u8,
    #[doc(hidden)]
    pub pivot_start: bool,
    pub min_impulse: f32,
    pub max_impulse: f32,
    pub impulse: f32,
    /// One for scalar rows, two or three on the first row of a vector limit, zero on its remaining rows.
    #[doc(hidden)]
    pub magnitude_axes: u8,
}

impl Row {
    #[doc(hidden)]
    #[inline]
    pub fn valid(&self) -> bool {
        self.target.is_finite() && self.impulse.is_finite() && self.jacobian.iter().all(|j| j.linear.is_finite() && j.angular.is_finite())
            && self.min_impulse <= self.max_impulse && self.min_impulse < f32::INFINITY && self.max_impulse > f32::NEG_INFINITY
    }

    /// Constrain one body against the inertial world, including a pure torque row.
    pub fn single(body: BodyId, jacobian: Jacobian, target: f32, limits: [f32; 2]) -> Self {
        Self { bodies: [body, body], mechanism: None, compliance: 0.0, jacobian: [jacobian, Jacobian::default()], target,
            position_target: None, joint_pose_mass: false, midpoint_axis: 0, pivot_start: false, min_impulse: limits[0], max_impulse: limits[1], impulse: 0.0, magnitude_axes: 1,
        }
    }

    /// Constrain B's point velocity minus A's along a unit world axis. Offsets are measured from each centre of mass.
    pub fn point(bodies: [BodyId; 2], offsets: [Vec3; 2], axis: Vec3, target: f32, limits: [f32; 2]) -> Self {
        Self { bodies, mechanism: None, compliance: 0.0, jacobian: [Jacobian { linear: -axis, angular: offsets[0].cross(-axis) },
            Jacobian { linear: axis, angular: offsets[1].cross(axis) }], target, position_target: None, joint_pose_mass: false, midpoint_axis: 0, pivot_start: false,
            min_impulse: limits[0], max_impulse: limits[1], impulse: 0.0, magnitude_axes: 1 }
    }

    /// Keep a full pivot together so the pose solve can account for the finite rotation of its arms.
    pub fn pivot(bodies: [BodyId; 2], offsets: [Vec3; 2]) -> [Self; 3] {
        let mut rows = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| Self::point(bodies, offsets, axis, 0.0, [f32::NEG_INFINITY, f32::INFINITY]));
        rows[0].pivot_start = true;
        rows
    }

    /// Use the measured joint mass and angular response for the pose solve.
    pub fn use_joint_pose_mass(&mut self) { self.joint_pose_mass = true; }

    /// Three bilateral point rows authored at a common midpoint, in an orthonormal basis.
    /// Set all three pose targets before emitting the rows consecutively.
    pub fn use_midpoint_block(rows: &mut [Self; 3]) {
        for (row, axis) in rows.iter_mut().zip(1..=3) { row.midpoint_axis = axis; }
    }
}
