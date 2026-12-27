//! What the crate `engine` has of `world::physics::rows`, which itself is in `solver`

use super::*;
use crate::in_engine::Engine;
use crate::in_engine::State;
use glam::Mat3;
use glam::Vec3;
use std::cell::OnceCell;
use std::cell::RefCell;
use super::super::broad::{Broad, GeometryOwner};
use super::super::collide::Pose;

/// Read-only state for a solver substep. Keep InstanceIds across frames and resolve them here.
pub struct Step<'a> {
    pub state: &'a State,
    pub dt: f32,
    pub frame_dt: f32,
    schedule: Schedule,
    bodies: &'a Bodies,
    world_clock: &'a WorldClock,
    broad: &'a Broad,
    geometry_ready: OnceCell<()>,
    sole_source: bool,
    invalid_rotations: &'a RefCell<Vec<BodyId>>,
}

impl<'a> Step<'a> {
    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)]
    pub fn new(state: &'a State, bodies: &'a Bodies, broad: &'a Broad, world_clock: &'a WorldClock,
        invalid_rotations: &'a RefCell<Vec<BodyId>>, schedule: Schedule) -> Self {
        Self { state, bodies, broad, world_clock, invalid_rotations, schedule, frame_dt: schedule.frame_dt, dt: super::super::FINE_DT, geometry_ready: OnceCell::new(), sole_source: false }
    }

    pub fn body(&self, part: InstanceId) -> Option<BodyId> { self.bodies.endpoint_body(part) }
    pub fn root(&self, id: BodyId) -> InstanceId { self.bodies.meta[id].root }
    pub fn cadence(&self, id: BodyId) -> Cadence { self.schedule.cadence(self.bodies.meta[id].clock()) }
    /// Endpoint cadence at a particular numeric slice of the current scheduler frame.
    pub fn cadence_at(&self, id: BodyId, slice: usize) -> Cadence {
        Schedule { slice, ..self.schedule }.cadence(self.bodies.meta[id].clock())
    }
    /// Read during row emission, after the current frame's mechanism rates have been selected.
    pub fn world_starts(&self) -> WorldStarts { self.world_clock.starts(self.bodies, self.schedule) }
    pub fn world_start(&self) -> bool { self.world_starts().contains(self.schedule.slice) }
    #[doc(hidden)]
    pub fn fine_tick(&self) -> usize { self.schedule.first + self.schedule.slice }
    #[doc(hidden)]
    pub fn adaptive_translation(&self) -> bool { !self.world_clock.fixed.get() }
    #[doc(hidden)]
    pub fn pairs_rider(&self, id: BodyId) -> bool {
        self.adaptive_translation() && self.bodies.light_rider(id)
    }
    #[doc(hidden)]
    pub fn first_frame(&self, id: BodyId) -> bool { self.bodies.meta[id].first }

    /// A controller may be registered after a free-flight prefix but
    /// before that body has taken its first full interval.
    #[doc(hidden)]
    pub fn starting_fine(&self, id: BodyId) -> bool {
        let m = &self.bodies.meta[id];
        m.first || m.active_since.is_some_and(|t| t / 4 == self.fine_tick() / 4)
    }

    /// Two complete numeric slices on this body's adaptive half-step grid.
    /// A callback or a birth-rate change between those slices keeps the ordinary step.
    pub(crate) fn starts_translation_pair(&self, id: BodyId) -> bool {
        self.schedule.starts_translation_pair(self.bodies.meta[id].rate_change)
    }
    pub fn parts(&self, id: BodyId) -> &[InstanceId] { &self.bodies.parts[self.bodies.meta[id].parts.clone()] }
    /// Number of assembly members, including welded followers omitted from collision geometry.
    pub fn member_count(&self, id: BodyId) -> usize { self.bodies.meta[id].member_count() }
    pub fn awake_bodies(&self) -> impl Iterator<Item = BodyId> + '_ {
        self.bodies.awake.iter().copied().filter(|&id| self.awake(id))
    }
    /// Preserve the solved translation and publish the undefined orientation and velocities on this body.
    pub fn invalidate_rotation_at_writeback(&self, body: BodyId) {
        if self.bodies.live(body) && self.awake(body) { self.invalid_rotations.borrow_mut().push(body); }
    }

    /// Whether this body has a prospective contact in the last swept broadphase query before emission.
    pub fn has_contact_candidate(&self, id: BodyId) -> bool {
        self.bodies.pair_epoch != 0 && self.bodies.live(id) && self.bodies.meta[id].pair_epoch == self.bodies.pair_epoch
    }

    /// World-space angular impulse that produces a change in angular velocity for a mobile assembly.
    pub fn angular_impulse(&self, body: BodyId, delta_world_spin: Vec3) -> Vec3 {
        if self.bodies.live(body) && self.bodies.inv_mass[body] > 0.0 && delta_world_spin.is_finite() {
            self.bodies.angular_impulse(body, delta_world_spin)
        } else { Vec3::ZERO }
    }

    /// Angular impulse through the diagonal of the inertia in `frame`, products of inertia dropped.
    pub fn diagonal_angular_impulse(&self, body: BodyId, frame: Mat3, delta_world_spin: Vec3) -> Vec3 {
        if self.bodies.live(body) && self.bodies.inv_mass[body] > 0.0 && delta_world_spin.is_finite() {
            self.bodies.diagonal_angular_impulse(body, frame, delta_world_spin)
        } else { Vec3::ZERO }
    }

    pub fn centre(&self, id: BodyId) -> Vec3 { self.bodies.pos[id] }
    pub fn inverse_mass(&self, id: BodyId) -> f32 { self.bodies.inv_mass[id] }
    /// Traction is proportional to the assembly mass. Taking the reciprocal
    /// of inverse mass can discard a bit on light assemblies.
    pub fn mass(&self, id: BodyId) -> f32 { self.bodies.meta[id].mass }
    /// World-space inverse inertia at the current orientation. Fixed and retired ends have no response.
    pub fn inverse_inertia(&self, id: BodyId) -> Mat3 {
        if self.bodies.live(id) && self.bodies.inv_mass[id] > 0.0 { self.bodies.inv_inertia[id] } else { Mat3::ZERO }
    }
    pub fn geometry_bounds(&self, id: BodyId) -> Option<(Vec3, Vec3)> {
        self.geometry_ready.get_or_init(|| self.broad.prepare_geometry(self.bodies));
        self.broad.geometry_bounds(self.bodies, id)
    }
    #[inline]
    pub fn collider_bounds(&self, piece: &Collider) -> (Vec3, Vec3) { Broad::collider_bounds(piece) }
    #[doc(hidden)]
    pub fn uncoupled(&self, body: BodyId) -> bool { self.sole_source && !self.has_contact_candidate(body) }
    pub fn upright_principal_axis(&self, id: BodyId) -> bool {
        let up = self.bodies.inv_inertia[id].y_axis;
        up.x == 0.0 && up.z == 0.0
    }

    /// Visit the collidable pieces whose current world bounds meet a box, excluding the
    /// owner's assembly and other WorldRoots. Multiple pieces can belong to the same part.
    pub fn visit_geometry(&self, owner: BodyId, lo: Vec3, hi: Vec3, visit: impl FnMut(&Collider)) {
        self.geometry_ready.get_or_init(|| self.broad.prepare_geometry(self.bodies));
        self.broad.visit_geometry(self.bodies, owner, lo, hi, visit);
    }

    #[doc(hidden)]
    pub fn visit_floor_geometry(&self, owner: GeometryOwner, lo: Vec3, hi: Vec3, visit: impl FnMut(&Collider)) {
        self.geometry_ready.get_or_init(|| self.broad.prepare_geometry(self.bodies));
        self.broad.visit_floor_geometry(self.bodies, owner, lo, hi, visit);
    }
    pub fn velocities(&self, id: BodyId) -> (Vec3, Vec3) { (self.bodies.velocity.linear[id], self.bodies.velocity.spin[id]) }

    fn drive_sample(&self, id: BodyId) -> Option<&DriveSample> {
        let tick = self.schedule.first.wrapping_add(self.schedule.slice);
        self.bodies.drive_samples.sample(id, self.root(id), tick)
    }

    /// Script impulse admitted to this assembly, with the duration of its first physical interval.
    pub fn incoming_impulse(&self, id: BodyId) -> Option<IncomingImpulse> {
        self.drive_sample(id).map(|s| IncomingImpulse { start_tick: s.tick, linear_delta: s.delta.0, angular_delta: s.delta.1, dt: s.stride as f32 / 240.0 })
    }

    /// Drive feedback excludes the incoming script impulse while retaining forces from preceding solver slices.
    pub fn drive_velocities(&self, id: BodyId) -> (Vec3, Vec3) {
        let (linear, spin) = self.velocities(id);
        self.drive_sample(id).map_or((linear, spin), |s| (linear - s.delta.0, spin - s.delta.1))
    }

    /// Limit the length of the accumulated impulses of the last two or three orthogonal rows.
    /// Pass the full emission buffer and its length before appending the rows. Their ordered body pair must be the same.
    pub fn limit_magnitude(&self, rows: &mut [Row], first: usize, max_impulse: f32) {
        let group = &mut rows[first..];
        assert!((2..=3).contains(&group.len()) && group.iter().all(|row| row.bodies == group[0].bodies && row.mechanism == group[0].mechanism && row.magnitude_axes == 1));
        assert!(max_impulse >= 0.0);
        if max_impulse.is_infinite() { return; }
        for row in &mut *group {
            row.min_impulse = -max_impulse;
            row.max_impulse = max_impulse;
            row.magnitude_axes = 0;
        }
        group[0].magnitude_axes = group.len() as u8;
    }

    /// True for a body participating in this step. An anchored endpoint can still have conveyor velocity.
    pub fn awake(&self, id: BodyId) -> bool { self.bodies.meta[id].prepared && !self.bodies.meta[id].held }
    pub(crate) fn scheduled(&self, id: BodyId) -> bool { self.bodies.meta[id].prepared }

    pub fn part_pose(&self, part: InstanceId) -> Option<Pose> {
        self.bodies.endpoint_pose(part)
    }

    /// Prescribed point velocity and spin of a retained part represented by the inertial world.
    /// Ordinary bodies already include their kinematic velocity in the row Jacobian.
    pub fn fixed_endpoint_motion(&self, part: InstanceId, point: Vec3) -> Option<(Vec3, Vec3)> {
        let binding = self.bodies.endpoints.binding(part)?;
        (self.bodies.endpoints.world == Some(binding.body))
            .then(|| super::super::gravity::anchored_point_velocity(self.state, binding.root, point))
    }
}

pub trait Source {
    /// Called after queued ownership and sleep changes have reached the source.
    fn active(&self) -> bool;
    /// Called outside property hooks so sources can change inputs while borrowing their own registry.
    fn bodies_changed(&mut self, _step: &Step<'_>, _changes: &[BodyChange]) {}
    /// Retained parts whose ownership or authored frame changed since the preceding notification.
    fn endpoints_changed(&mut self, _step: &Step<'_>, _parts: &[InstanceId]) {}
    /// Once per frame, identify active constraint endpoints before their island cadence is selected.
    fn connections(&mut self, _step: &Step<'_>, _out: &mut Vec<Connection>) {}
    /// A sensor can request another visit even when its first visit emitted no rows.
    fn continuous(&self) -> bool { false }
    fn emit(&mut self, step: &Step<'_>, rows: &mut Vec<Row>);
    /// Names each body that its last rows moved toward a goal by position alone, and that isn't there yet.
    fn carried(&mut self, _keep: &mut dyn FnMut(BodyId)) {}
    /// Solved impulses in emission order, for warm starting and force readings.
    fn solved(&mut self, _rows: &[Row]) {}
    /// After the frame's last step, with its final poses, before `end_frame`.
    fn after_frame(&mut self, _step: &Step<'_>) {}
    /// Publish deferred effects after all body poses and velocities have been written for this frame.
    fn end_frame(&mut self, _state: &mut State) {}
    /// Riders linked to a floor across a gap in the most recent emission.
    fn supports(&self) -> &[(BodyId, BodyId)] { &[] }
}

pub fn register(engine: &Engine, source: impl Source + 'static) {
    if let Some(scene) = &mut engine.state.borrow_mut().physics {
        scene.bodies.observed = true;
        scene.sources.list.push(Box::new(source));
    }
}

/// Retain the transform and inertial owner of a part referenced by an enabled constraint.
pub fn retain_endpoint(state: &mut State, part: InstanceId) {
    if let Some(scene) = &mut state.physics { scene.bodies.endpoints.retain(part); }
}

/// Retained endpoints that can inherit a write to this assembly root.
pub fn retained_parts_at_root(state: &State, root: InstanceId) -> &[InstanceId] {
    state.physics.as_ref().map_or(&[], |scene| scene.bodies.endpoints.at_root(root))
}

pub fn release_endpoint(state: &mut State, part: InstanceId) {
    if let Some(scene) = &mut state.physics { scene.bodies.endpoints.release(part); }
}

/// Wake a mechanism after a limit, control input or applied force changes.
pub fn wake(state: &mut State, part: InstanceId) {
    if let Some(scene) = &mut state.physics && let Some(id) = scene.bodies.endpoint_body(part) {
        scene.sleep_changed |= scene.sleep.wake(&mut scene.bodies, id, &mut scene.events);
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Sources {
    #[doc(hidden)]
    pub world_clock: WorldClock,
    list: Vec<Box<dyn Source>>,
    initialized: usize,
    initial: Vec<BodyChange>,
    ends: Vec<usize>,
    #[doc(hidden)]
    pub rows: Vec<Row>,
    #[doc(hidden)]
    pub point_starts: Vec<usize>,
    #[doc(hidden)]
    pub connections: Vec<Connection>,
    #[doc(hidden)]
    pub invalid_rotations: RefCell<Vec<BodyId>>,
}

impl Sources {
    pub fn active_count(&self) -> usize { self.list.iter().filter(|s| s.active()).count() }

    pub fn only_source(&self) -> bool { self.list.iter().filter(|s| s.active()).take(2).count() == 1 }

    pub fn clear_rows(&mut self) {
        self.rows.clear();
        self.point_starts.clear();
    }

    pub fn notify(&mut self, state: &State, bodies: &mut Bodies, broad: &Broad, schedule: Schedule) {
        if bodies.changes.iter().any(|e| matches!(e.kind, BodyChangeKind::Removed | BodyChangeKind::Changed)) {
            self.clear_rows();
        }
        let step = Step::new(state, bodies, broad, &self.world_clock, &self.invalid_rotations, schedule);
        if !bodies.changes.is_empty() {
            for source in &mut self.list[..self.initialized] { source.bodies_changed(&step, &bodies.changes); }
        }
        if self.initialized < self.list.len() {
            self.initial.clear();
            for (body, assembly) in bodies.meta.iter().enumerate().filter(|(_, m)| !m.parts.is_empty()) {
                self.initial.push(BodyChange { body, root: assembly.root, kind: BodyChangeKind::Added });
            }
            for source in &mut self.list[self.initialized..] { source.bodies_changed(&step, &self.initial); }
            self.initialized = self.list.len();
        }
        if !bodies.endpoints.changed.is_empty() {
            for source in &mut self.list { source.endpoints_changed(&step, &bodies.endpoints.changed); }
        }
        bodies.changes.clear();
        bodies.endpoints.changed.clear();
    }

    pub fn pending(&self) -> bool { self.initialized < self.list.len() }
    pub fn connect(&mut self, state: &State, bodies: &Bodies, broad: &Broad, schedule: Schedule) {
        self.connections.clear();
        let step = Step::new(state, bodies, broad, &self.world_clock, &self.invalid_rotations, schedule);
        for source in &mut self.list {
            if !source.active() { continue; }
            source.connections(&step, &mut self.connections);
        }
    }
    pub fn emission_mask(&self, bodies: &Bodies, frame: Schedule) -> u8 {
        if self.list.iter().any(|source| source.active() && source.continuous()) { return 0b1111; }
        self.connections.iter().map(|edge| edge.bodies).chain(self.rows.iter().map(|row| row.bodies))
            .flatten().filter(|&id| bodies.live(id) && bodies.meta[id].prepared)
            .fold(0, |mask, id| mask | bodies.meta[id].clock().emission_mask(frame))
    }
    pub fn emit(&mut self, state: &State, bodies: &Bodies, broad: &Broad, schedule: Schedule) {
        self.clear_rows();
        self.ends.clear();
        let sole_source = self.only_source();
        let mut step = Step::new(state, bodies, broad, &self.world_clock, &self.invalid_rotations, schedule);
        step.sole_source = sole_source;
        for source in &mut self.list {
            if source.active() { source.emit(&step, &mut self.rows); }
            self.ends.push(self.rows.len());
        }
    }

    /// Keeps the bodies a source still carries to a goal awake: such a body has no velocity for the sleep test to see.
    pub fn keep_carried_awake(&mut self, bodies: &mut Bodies) {
        for source in &mut self.list {
            if !source.active() { continue; }
            source.carried(&mut |id| if bodies.live(id) { bodies.meta[id].quiet = 0.0; });
        }
    }

    pub fn solved(&mut self) {
        let mut start = 0;
        for (source, &end) in self.list.iter_mut().zip(&self.ends) {
            source.solved(&self.rows[start..end]);
            start = end;
        }
    }

    pub fn after_frame(&mut self, state: &State, bodies: &Bodies, broad: &Broad, schedule: Schedule) {
        if !self.list.iter().any(|source| source.active()) { return; }
        let step = Step::new(state, bodies, broad, &self.world_clock, &self.invalid_rotations, schedule);
        for source in &mut self.list {
            if source.active() { source.after_frame(&step); }
        }
    }

    pub fn end_frame(&mut self, state: &mut State) {
        for source in &mut self.list { source.end_frame(state); }
    }

    pub fn record_support(&self, bodies: &mut Bodies) {
        for source in &self.list {
            if source.active() {
                for &(rider, floor) in source.supports() {
                    if bodies.live(rider) && bodies.live(floor) && bodies.meta[rider].prepared && !bodies.meta[rider].held
                        && rider != floor && bodies.meta[rider].world == bodies.meta[floor].world {
                        bodies.meta[rider].support = Some(floor);
                    }
                }
            }
        }
    }
}
