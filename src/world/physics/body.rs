use std::ops::Range;
use glam::{Mat3, Quat, Vec3};
use crate::InstanceId;
use super::{collide::{Pose, Shape}, contact::Material};
use crate::world::gravity::{Body, Motion, in_solver::{momentum_turn, physical_turn}};


pub type BodyId = usize;

#[doc(hidden)]
pub struct Assembly {
    pub(super) published_awake: usize,
    #[doc(hidden)]
    pub parts: Range<usize>,
    #[doc(hidden)]
    pub shapes: Range<usize>,
    #[doc(hidden)]
    pub world: InstanceId,
    #[doc(hidden)]
    pub root: InstanceId,
    #[doc(hidden)]
    pub valid: bool,
    #[doc(hidden)]
    pub invalid_rotation: bool,
    /// Its rotation has stopped changing by rounding ([`crate::world::gravity::settle_rotation`]).
    #[doc(hidden)]
    pub settled: bool,
    #[doc(hidden)]
    pub radius: f32,
    #[doc(hidden)]
    pub mass: f32,
    /// Multiplies the physical inverse mass to give the joint pose response m^-0.3.
    #[doc(hidden)]
    pub joint_pose_scale: f32,
    #[doc(hidden)]
    pub flight_shape: super::FlightShape,
    #[doc(hidden)]
    pub refresh: bool,
    #[doc(hidden)]
    pub first: bool,
    #[doc(hidden)]
    pub anchored: bool,
    /// True while this anchored body holds conservative placeholder box collider(s) awaiting
    /// lazy convex-hull expansion on first broadphase overlap.
    #[doc(hidden)]
    pub has_deferred: bool,
    #[doc(hidden)]
    pub visual_parts: usize,
    #[doc(hidden)]
    pub prepared: bool,
    #[doc(hidden)]
    pub near: bool,
    #[doc(hidden)]
    pub pair_epoch: u64,
    #[doc(hidden)]
    pub single_pair: bool,
    /// Most recent contact solve had one complete, level supporting face.
    #[doc(hidden)]
    pub level_support: bool,
    /// Load carried by the last complete support when the body went idle.
    #[doc(hidden)]
    pub sleeping_face: Option<Box<(super::broad::Pair, super::contact::Cache)>>,
    #[doc(hidden)]
    pub stride: usize,
    #[doc(hidden)]
    pub driven_rate: super::rate::DrivenRate,
    #[doc(hidden)]
    pub activity: super::rate::Activity,
    #[doc(hidden)]
    pub rate_change: Option<super::rows::RateChange>,
    #[doc(hidden)]
    pub min_edge: f32,
    #[doc(hidden)]
    pub through: usize,
    #[doc(hidden)]
    pub early_half_step: bool,
    #[doc(hidden)]
    pub flight_gravity: Option<Vec3>,
    #[doc(hidden)]
    pub flight_width: usize,
    /// A rotation promoted in free flight stays fine for one quarter second.
    #[doc(hidden)]
    pub spin_until: usize,
    #[doc(hidden)]
    pub contact: bool,
    /// Assembly carrying this body across its leg clearance.
    #[doc(hidden)]
    pub support: Option<BodyId>,
    #[doc(hidden)]
    pub constrained: bool,
    /// Pending upright motor advance, in fine ticks.
    #[doc(hidden)]
    pub yaw_width: Option<usize>,
    #[doc(hidden)]
    pub held: bool,
    #[doc(hidden)]
    pub reframe: bool,
    #[doc(hidden)]
    pub changed: bool,
    #[doc(hidden)]
    pub quiet: f32,
    /// First world tick of the current awake interval. A velocity edit on
    /// an already active assembly does not renew its startup delay.
    #[doc(hidden)]
    pub active_since: Option<usize>,
    /// Recent angular motion at the bounding sphere, in studs/s, for sleep eligibility.
    #[doc(hidden)]
    pub sleep_rim: f32,
    #[doc(hidden)]
    pub recheck: bool,
    #[doc(hidden)]
    pub resized_asleep: bool,
    /// Duration applied to the last integrated pose correction, including any rate-change trim.
    #[doc(hidden)]
    pub last_pose_dt: f32,
    #[doc(hidden)]
    pub predicted: Motion,
    #[doc(hidden)]
    pub start: Vec3,
    #[doc(hidden)]
    pub start_rot: Quat,
    #[doc(hidden)]
    pub last_linear: Vec3,
    #[doc(hidden)]
    pub last_spin: Vec3,
    /// A single-part SkateboardPlatform assembly's own force (spec/skateboard.md).
    #[doc(hidden)]
    pub board: Option<super::skateboard::Board>,
    /// The board's controller after this frame's free-flight prediction, kept if the prediction is published.
    #[doc(hidden)]
    pub board_flight: Option<super::skateboard::Board>,
}

impl Assembly {
    /// Replace this assembly's contribution to Workspace:GetNumAwakeParts.
    pub fn publish_awake(&mut self, total: &mut usize, count: usize) {
        if self.published_awake != count {
            *total = *total - self.published_awake + count;
            self.published_awake = count;
        }
    }

    /// Studio 0.747 events/awake-visual-members counts every welded follower, including massless visual parts.
    pub fn member_count(&self) -> usize { self.parts.len() + self.visual_parts }
    pub fn clock(&self) -> super::rows::Clock {
        self.driven_rate.clock(super::rows::Clock { stride: self.stride, rate_change: self.rate_change })
    }
}

#[doc(hidden)]
pub enum FloorGeometry {
    Collider,
    /// One member represents the whole part for rays, including all of its sharp hulls.
    Mesh(Box<MeshFloor>),
    OtherMeshPiece,
    /// A piece of the Terrain's surface, with its cell's material (the Terrain's own Material says nothing of its cells).
    Terrain(crate::reflection::EnumItemId),
}

impl FloorGeometry {
    pub fn material(&self) -> Option<crate::reflection::EnumItemId> {
        if let Self::Terrain(material) = self { Some(*material) } else { None }
    }
}

#[doc(hidden)]
pub struct MeshFloor {
    #[doc(hidden)]
    pub size: Vec3,
    #[doc(hidden)]
    pub centre: Vec3,
    #[doc(hidden)]
    pub half: Vec3,
}

pub struct Collider {
    pub body: BodyId,
    pub part: InstanceId,
    pub serial: u32,
    pub entered: u64,
    pub shape: Shape,
    #[doc(hidden)]
    pub floor_geometry: FloorGeometry,
    /// Origin and axes in the part's local frame. Convex pieces of a part have separate poses.
    #[doc(hidden)]
    pub local: Pose,
    #[doc(hidden)]
    pub from_body: Pose,
    pub pose: Pose,
    /// Index in the assembly's flat parts array, also addressing part_pose and part_shapes.
    pub part_index: usize,
    pub centre: Vec3,
    pub half: Vec3,
    pub group: u32,
    pub mask: u32,
    pub collidable: bool,
    pub can_touch: bool,
    pub interested: bool,
    /// Placeholder box collider for an anchored MeshPart whose convex hulls are decoded lazily on
    /// first broadphase overlap.
    pub deferred_mesh: bool,
    #[doc(hidden)]
    pub material: Material,
}

impl Collider {
    pub fn allows(&self, other: &Self) -> bool {
        // An unregistered group has id -1. PhysicsService and WorldRoot queries allow such a pair.
        self.group == 0 || other.group == 0 || self.mask & other.group != 0 && other.mask & self.group != 0
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Velocities {
    #[doc(hidden)]
    pub linear: Vec<Vec3>,
    #[doc(hidden)]
    pub spin: Vec<Vec3>,
}

const NONE: usize = usize::MAX;

#[derive(Default)]
struct Ranges(Vec<Range<usize>>);

impl Ranges {
    fn resize(&mut self, old: Range<usize>, len: usize, end: usize) -> Range<usize> {
        if old.len() == len { return old; }
        self.give(old);
        self.take(len, end)
    }

    fn take(&mut self, len: usize, end: usize) -> Range<usize> {
        if len != 0 && let Some(i) = self.0.iter().position(|r| r.len() >= len) {
            let start = self.0[i].start;
            self.0[i].start += len;
            if self.0[i].is_empty() { self.0.remove(i); }
            start..start + len
        } else { end..end + len }
    }

    fn give(&mut self, mut range: Range<usize>) {
        if range.is_empty() { return; }
        let mut i = self.0.partition_point(|r| r.start < range.start);
        if i > 0 && self.0[i - 1].end == range.start {
            i -= 1;
            range.start = self.0.remove(i).start;
        }
        if i < self.0.len() && self.0[i].start == range.end { range.end = self.0.remove(i).end; }
        self.0.insert(i, range);
    }
}

fn put<T>(items: &mut Vec<T>, at: usize, item: T) {
    if at == items.len() { items.push(item); } else { items[at] = item; }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Pieces {
    #[doc(hidden)]
    pub masses: Vec<crate::world::gravity::LocalMass>,
    #[doc(hidden)]
    pub poses: Vec<Pose>,
    #[doc(hidden)]
    pub ranges: Vec<Range<usize>>,
    #[doc(hidden)]
    pub colliders: Vec<Collider>,
}

impl Pieces {
    pub fn clear(&mut self) { self.masses.clear(); self.poses.clear(); self.ranges.clear(); self.colliders.clear(); }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Bodies {
    #[doc(hidden)]
    pub pair_epoch: u64,
    #[doc(hidden)]
    pub observed: bool,
    #[doc(hidden)]
    pub endpoints: super::endpoint::Endpoints,
    #[doc(hidden)]
    pub mixed: usize,
    #[doc(hidden)]
    pub changes: Vec<super::rows::BodyChange>,
    #[doc(hidden)]
    pub meta: Vec<Assembly>,
    #[doc(hidden)]
    pub parts: Vec<InstanceId>,
    #[doc(hidden)]
    pub part_mass: Vec<crate::world::gravity::LocalMass>,
    #[doc(hidden)]
    pub part_pose: Vec<Pose>,
    #[doc(hidden)]
    pub part_shapes: Vec<Range<usize>>,
    #[doc(hidden)]
    pub shapes: Vec<Collider>,
    #[doc(hidden)]
    pub pos: Vec<Vec3>,
    #[doc(hidden)]
    pub rot: Vec<Quat>,
    #[doc(hidden)]
    pub rot_mat: Vec<Mat3>,
    #[doc(hidden)]
    pub velocity: Velocities,
    #[doc(hidden)]
    pub drive_samples: super::rows::DriveSamples,
    /// Previous fixed-plane poses still supporting a sleeping part on
    /// the first solve after a scripted translation.
    #[doc(hidden)]
    pub waking: Vec<(super::broad::Pair, Pose, super::contact::Cache)>,
    #[doc(hidden)]
    pub before_contact_forces: Velocities,
    #[doc(hidden)]
    pub correction: Velocities,
    #[doc(hidden)]
    pub inv_mass: Vec<f32>,
    #[doc(hidden)]
    pub inv_inertia: Vec<Mat3>,
    local_inverse: Vec<Mat3>,
    local_inertia: Vec<Mat3>,
    #[doc(hidden)]
    pub awake: Vec<BodyId>,
    pub(super) awake_slot: Vec<usize>,
    vacant: Vec<BodyId>,
    /// Anchored assemblies made since the last frame end, which clears their `first` (physics/mod.rs `anchored_first_frame`).
    #[doc(hidden)]
    pub anchored_born: Vec<BodyId>,
    part_space: Ranges,
    shape_space: Ranges,
    #[doc(hidden)]
    pub by_part: Vec<Option<(InstanceId, BodyId, usize)>>,
    /// Number of live anchored assemblies currently holding deferred mesh placeholder colliders.
    #[doc(hidden)]
    pub deferred_count: usize,
}

#[inline(always)]
fn clean_f32(v: f32) -> bool {
    let bits = v.to_bits();
    (bits & 0x7fff_ffff) < 0x7f80_0000 && bits != 0x8000_0000
}

#[inline]
fn clean_vec3(v: Vec3) -> bool {
    clean_f32(v.x) && clean_f32(v.y) && clean_f32(v.z)
}

#[inline]
fn clean_mat3(m: Mat3) -> bool {
    clean_vec3(m.x_axis) && clean_vec3(m.y_axis) && clean_vec3(m.z_axis)
}

#[doc(hidden)]
pub use crate::world::gravity::in_solver::TRAPEZOID;

impl Bodies {
    pub fn notice(&mut self, body: BodyId, kind: super::rows::BodyChangeKind) {
        if self.observed {
            self.changes.push(super::rows::BodyChange { body, root: self.meta[body].root, kind });
        }
    }

    #[doc(hidden)]
    pub fn add(&mut self, world: InstanceId, parts: &[InstanceId], body: Body, anchored: bool) -> BodyId {
        self.install(None, world, parts, body, anchored.then_some(parts[0]), &mut Pieces::default())
    }

    pub fn valid(body: &Body) -> bool {
        body.mass.is_finite() && body.mass > 0.0 && body.mass.recip().is_finite()
            && body.centre.is_finite() && body.inertia.is_finite()
    }

    pub fn install(&mut self, reuse: Option<BodyId>, world: InstanceId, members: &[InstanceId], body: Body,
        anchor: Option<InstanceId>, pieces: &mut Pieces) -> BodyId {
        let anchored = anchor.is_some();
        let id = reuse.or_else(|| self.vacant.pop()).unwrap_or(self.pos.len());
        let old_parts = reuse.map_or(0..0, |id| self.meta[id].parts.clone());
        let old_shapes = reuse.map_or(0..0, |id| self.meta[id].shapes.clone());
        let recheck = reuse.is_some_and(|id| self.meta[id].recheck && !anchored) && self.parts[old_parts.clone()] == *members;
        let quiet = reuse.filter(|_| recheck).map_or(0.0, |id| self.meta[id].quiet);
        let parts = self.part_space.resize(old_parts, members.len(), self.parts.len());
        let shapes = self.shape_space.resize(old_shapes, pieces.colliders.len(), self.shapes.len());
        let valid = Self::valid(&body) && pieces.poses.iter().all(|p| p.pos.is_finite() && p.rot.is_finite());
        let inverse_mass = if valid && !anchored { body.mass.recip() } else { 0.0 };
        let inverse = Self::inverse_inertia(inverse_mass, body.inertia);
        let root = anchor.unwrap_or_else(|| members[0]);
        let previous = reuse.map(|id| &self.meta[id]).filter(|m| m.root == root && m.anchored == anchored);
        let first = previous.is_none_or(|m| m.first);
        let rate_change = previous.and_then(|m| m.rate_change);
        let early_half_step = previous.is_some_and(|m| m.early_half_step);
        put(&mut self.meta, id, Assembly {
            published_awake: 0,
            support: None,
            root, mass: body.mass, joint_pose_scale: if inverse_mass > 0.0 { body.mass.powf(0.7) } else { 1.0 },
            valid, invalid_rotation: false, settled: false, visual_parts: 0, world, parts: parts.clone(), shapes: shapes.clone(),
            first, anchored, has_deferred: false, refresh: true, prepared: false, near: false, pair_epoch: 0, single_pair: false, level_support: false, sleeping_face: None,
            stride: 1, driven_rate: Default::default(), activity: Default::default(), rate_change, min_edge: f32::INFINITY, through: 0, contact: false, constrained: false, yaw_width: None, held: false,
            reframe: false, changed: false, quiet, active_since: None, sleep_rim: 0.0, recheck, resized_asleep: false, radius: 0.0,
            last_pose_dt: 0.0, flight_shape: super::FlightShape::Other, flight_gravity: None, flight_width: 4, spin_until: 0, early_half_step, start: body.centre, start_rot: Quat::IDENTITY, last_linear: Vec3::ZERO, last_spin: Vec3::ZERO, board: None, board_flight: None,
            predicted: Motion { linear: Vec3::ZERO, omega: Vec3::ZERO, moved: Vec3::ZERO, single_pose: None, turn: Quat::IDENTITY, centre: None },
        });
        if first && anchored { self.anchored_born.push(id); }
        put(&mut self.pos, id, body.centre);
        put(&mut self.rot, id, Quat::IDENTITY);
        put(&mut self.rot_mat, id, Mat3::IDENTITY);
        put(&mut self.velocity.linear, id, Vec3::ZERO);
        put(&mut self.velocity.spin, id, Vec3::ZERO);
        put(&mut self.before_contact_forces.linear, id, Vec3::ZERO);
        put(&mut self.before_contact_forces.spin, id, Vec3::ZERO);
        put(&mut self.correction.linear, id, Vec3::ZERO);
        put(&mut self.correction.spin, id, Vec3::ZERO);
        put(&mut self.inv_mass, id, inverse_mass);
        put(&mut self.local_inverse, id, inverse);
        put(&mut self.local_inertia, id, body.inertia);
        put(&mut self.inv_inertia, id, inverse);
        put(&mut self.awake_slot, id, NONE);
        for (index, &part) in parts.clone().zip(members) {
            put(&mut self.parts, index, part);
            let slot = part.index as usize;
            if self.by_part.len() <= slot { self.by_part.resize(slot + 1, None); }
            self.by_part[slot] = Some((part, id, index));
        }
        for (index, mass) in parts.clone().zip(pieces.masses.drain(..)) { put(&mut self.part_mass, index, mass); }
        for (index, pose) in parts.clone().zip(pieces.poses.drain(..)) { put(&mut self.part_pose, index, pose); }
        for (index, r) in parts.clone().zip(pieces.ranges.drain(..)) { put(&mut self.part_shapes, index, shapes.start + r.start..shapes.start + r.end); }
        for (index, mut c) in shapes.zip(pieces.colliders.drain(..)) {
            c.body = id;
            c.part_index += parts.start;
            put(&mut self.shapes, index, c);
        }
        if inverse_mass != 0.0 { self.activate(id); }
        id
    }

    pub fn activate(&mut self, id: BodyId) {
        if self.awake_slot[id] == NONE {
            self.awake_slot[id] = self.awake.len();
            self.awake.push(id);
        }
    }

    #[doc(hidden)]
    pub fn deactivate(&mut self, id: BodyId) {
        let at = std::mem::replace(&mut self.awake_slot[id], NONE);
        if at != NONE {
            self.awake.swap_remove(at);
            if let Some(&moved) = self.awake.get(at) { self.awake_slot[moved] = at; }
        }
    }

    pub fn invalidate(&mut self, id: BodyId) {
        self.meta[id].valid = false;
        self.deactivate(id);
    }

    pub fn visual_count(&mut self, id: BodyId, count: usize) {
        let previous = std::mem::replace(&mut self.meta[id].visual_parts, count);
        if count != 0 && previous == 0 { self.mixed += 1; }
        if count == 0 && previous != 0 { self.mixed -= 1; }
    }

    pub fn retire(&mut self, id: BodyId, reserved: bool) {
        self.visual_count(id, 0);
        self.drive_samples.discard(id);
        self.deactivate(id);
        let m = &mut self.meta[id];
        if m.has_deferred {
            m.has_deferred = false;
            self.deferred_count = self.deferred_count.saturating_sub(1);
        }
        for &part in &self.parts[m.parts.clone()] { self.by_part[part.index as usize] = None; }
        for s in &mut self.shapes[m.shapes.clone()] {
            s.shape = Shape::Box { half: Vec3::ZERO };
            s.floor_geometry = FloorGeometry::Collider;
            s.deferred_mesh = false;
        }
        m.valid = false;
        if !reserved {
            self.part_space.give(std::mem::replace(&mut m.parts, 0..0));
            self.shape_space.give(std::mem::replace(&mut m.shapes, 0..0));
            self.vacant.push(id);
        }
    }

    /// Replaces the collider range of an anchored deferred-mesh body with its expanded real hulls.
    pub fn replace_shapes(&mut self, id: BodyId, pieces: &mut Pieces) {
        let old_shapes = self.meta[id].shapes.clone();
        for s in &mut self.shapes[old_shapes.clone()] {
            s.shape = Shape::Box { half: Vec3::ZERO };
            s.floor_geometry = FloorGeometry::Collider;
            s.deferred_mesh = false;
        }
        let shapes = self.shape_space.resize(old_shapes, pieces.colliders.len(), self.shapes.len());
        let parts = self.meta[id].parts.clone();
        self.meta[id].shapes = shapes.clone();
        if self.meta[id].has_deferred {
            self.meta[id].has_deferred = false;
            self.deferred_count = self.deferred_count.saturating_sub(1);
        }
        for (index, r) in parts.clone().zip(pieces.ranges.drain(..)) {
            put(&mut self.part_shapes, index, shapes.start + r.start..shapes.start + r.end);
        }
        for (index, mut c) in shapes.zip(pieces.colliders.drain(..)) {
            c.body = id;
            c.part_index += parts.start;
            c.deferred_mesh = false;
            put(&mut self.shapes, index, c);
        }
        self.place_shapes(id);
    }

    #[inline]
    pub fn find(&self, part: InstanceId) -> Option<BodyId> {
        self.slot(part).map(|(_, id, _)| id)
    }

    pub fn live(&self, id: BodyId) -> bool { self.meta.get(id).is_some_and(|m| m.valid) }

    #[inline]
    pub fn slot(&self, part: InstanceId) -> Option<(InstanceId, BodyId, usize)> {
        self.by_part.get(part.index as usize).copied().flatten().filter(|(p, _, _)| *p == part)
    }

    #[inline]
    pub fn place_shapes(&mut self, id: BodyId) {
        let pos = self.pos[id];
        if self.rot[id].to_array().map(f32::to_bits) == Quat::IDENTITY.to_array().map(f32::to_bits) {
            for shape in &mut self.shapes[self.meta[id].shapes.clone()] {
                shape.pose = if clean_vec3(shape.from_body.pos) && clean_mat3(shape.from_body.rot) {
                    Pose { pos: pos + shape.from_body.pos, rot: shape.from_body.rot }
                } else {
                    Pose { pos: pos + Mat3::IDENTITY * shape.from_body.pos, rot: Mat3::IDENTITY * shape.from_body.rot }
                };
            }
        } else {
            let rot = self.rot_mat[id];
            let clean_rot = clean_mat3(rot);
            for shape in &mut self.shapes[self.meta[id].shapes.clone()] {
                shape.pose = if clean_rot && shape.from_body.pos == Vec3::ZERO && shape.from_body.rot == Mat3::IDENTITY {
                    Pose { pos: pos + Vec3::ZERO, rot }
                } else {
                    Pose { pos: pos + rot * shape.from_body.pos, rot: rot * shape.from_body.rot }
                };
            }
        }
    }

    /// Point velocity before this physical interval's gravity and angular damping.
    pub fn incoming_at(&self, id: BodyId, offset: Vec3) -> Vec3 {
        let v = if self.inv_mass[id] == 0.0 { &self.velocity } else { &self.before_contact_forces };
        v.linear[id] + v.spin[id].cross(offset)
    }

    #[inline]
    pub fn momentum(&self, id: BodyId) -> Vec3 {
        self.angular_impulse(id, self.velocity.spin[id])
    }

    pub fn angular_impulse(&self, id: BodyId, delta_world_spin: Vec3) -> Vec3 {
        let r = self.rot_mat[id];
        r * (self.local_inertia[id] * (r.transpose() * delta_world_spin))
    }

    /// Like `angular_impulse`, but through the diagonal of the inertia read in `frame` (a part's
    /// world axes), products of inertia dropped.
    pub fn diagonal_angular_impulse(&self, id: BodyId, frame: Mat3, delta_world_spin: Vec3) -> Vec3 {
        let r = frame.transpose() * self.rot_mat[id];
        let local = r * self.local_inertia[id] * r.transpose();
        let diagonal = Mat3::from_diagonal(Vec3::new(local.x_axis.x, local.y_axis.y, local.z_axis.z));
        frame * (diagonal * (frame.transpose() * delta_world_spin))
    }
    pub fn local_inverse(&self, id: BodyId) -> Mat3 { self.local_inverse[id] }

    /// Express a newly assembled rig in the root's axes. In particular a
    /// jump can rebuild it twice while turning. The yaw motor still sees
    /// the same principal moments and integrates the full rotation.
    pub fn joint_frame(&mut self, id: BodyId, axes: Mat3, centre: Vec3, inertia: Mat3, inverse: Mat3) {
        if self.inv_mass[id] == 0.0 || !axes.is_finite() { return; }
        let parts = self.meta[id].parts.clone();
        for k in parts {
            let p = self.part_pose[k];
            let local = if self.parts[k] == self.meta[id].root {
                Pose { pos: -centre, rot: Mat3::IDENTITY }
            } else { Pose { pos: axes.transpose() * p.pos, rot: axes.transpose() * p.rot } };
            self.part_pose[k] = local;
            for shape in &mut self.shapes[self.part_shapes[k].clone()] {
                shape.from_body = local.compose(shape.local);
            }
        }
        self.local_inertia[id] = inertia;
        self.local_inverse[id] = if inertia.determinant() > 1e-6 && inverse.is_finite() { inverse }
            else { Self::inverse_inertia(self.inv_mass[id], inertia) };
        self.orientation_axes(id, Quat::from_mat3(&axes).normalize(), axes);
    }

    /// The body-frame inertia (its principal moments for a single part).
    pub fn local_inertia(&self, id: BodyId) -> Mat3 { self.local_inertia[id] }

    /// The heavy-torso and spread-weight controls independently force fine
    /// steps. The trace of the inertia is independent of orientation.
    #[doc(hidden)]
    pub fn light_rider(&self, id: BodyId) -> bool {
        let inertia = self.local_inertia(id);
        self.meta[id].mass < 32.0 && inertia.x_axis.x + inertia.y_axis.y + inertia.z_axis.z < 122.0
    }

    pub fn world_body(&self, id: BodyId) -> Body {
        let r = Mat3::from_quat(self.rot[id]);
        Body { mass: self.meta[id].mass, centre: self.pos[id], inertia: r * self.local_inertia[id] * r.transpose() }
    }

    pub fn set_frame(&mut self, id: BodyId, body: Body) {
        self.meta[id].settled = false;
        if self.meta[id].mass != body.mass {
            self.meta[id].mass = body.mass;
            self.meta[id].joint_pose_scale = if !self.meta[id].anchored && body.mass.is_finite() && body.mass > 0.0 { body.mass.powf(0.7) } else { 1.0 };
        }
        if !self.meta[id].anchored { self.inv_mass[id] = body.mass.recip(); }
        self.pos[id] = body.centre;
        self.rot[id] = Quat::IDENTITY;
        self.rot_mat[id] = Mat3::IDENTITY;
        self.local_inertia[id] = body.inertia;
        let inverse = Self::inverse_inertia(self.inv_mass[id], body.inertia);
        self.local_inverse[id] = inverse;
        self.inv_inertia[id] = inverse;
        self.meta[id].refresh = true;
        self.meta[id].quiet = 0.0;
    }

    #[doc(hidden)]
    pub fn inverse_inertia(inverse_mass: f32, inertia: Mat3) -> Mat3 {
        if inverse_mass == 0.0 { return Mat3::ZERO; }
        crate::world::gravity::finite_inverse_inertia(inertia).unwrap_or(Mat3::ZERO)
    }

    pub fn rotate(&mut self, id: BodyId, turn: Quat) {
        if turn == Quat::IDENTITY { return; }
        self.orientation(id, (turn * self.rot[id]).normalize());
    }

    /// The acceleration that takes gravity's place for this body: `g` itself unless it is a SkateboardPlatform.
    pub fn own_gravity(&self, id: BodyId, g: Vec3) -> Vec3 {
        match &self.meta[id].board {
            Some(board) => board.acceleration(self.rot_mat[id], g, self.velocity.linear[id], self.meta[id].mass),
            None => g,
        }
    }

    /// Advances a SkateboardPlatform's Steer controller by a solver step of `dt` from the spin at the start of the step.
    /// The impulse goes in after the step's damping: `add_steer`.
    pub fn steer(&mut self, id: BodyId, dt: f32) -> Option<Vec3> {
        let (rotation, spin) = (self.rot_mat[id], self.velocity.spin[id]);
        self.meta[id].board.as_mut()?.steer(rotation, spin, dt)
    }

    pub fn add_steer(&mut self, id: BodyId, impulse: Option<Vec3>) {
        if let Some(impulse) = impulse { self.velocity.spin[id] += self.inv_inertia[id] * impulse; }
    }

    pub fn apply_gravity(&mut self, id: BodyId, g: Vec3, dt: f32) {
        let parts = &self.meta[id].parts;
        let mass = (parts.len() == 1).then(|| (self.meta[id].mass, self.inv_mass[id]));
        self.velocity.linear[id] += crate::world::gravity::gravity_delta(g, dt, mass);
    }

    /// An upright motor publishes a root pose at each physical step.
    /// Its next step recovers the centroid from that rounded position.
    pub fn rider_centre(&self, id: BodyId, centre: Vec3, rotation: Mat3) -> Vec3 {
        let offset = rotation * self.part_pose[self.meta[id].parts.start].pos;
        (centre + offset) - offset
    }

    /// Pose observed inside an interval already integrated in this callback.
    /// An interrupted step retains all of its velocity change.
    #[doc(hidden)]
    pub fn intermediate_pose(&self, id: BodyId, slice: usize) -> (Vec3, Quat) {
        let m = &self.meta[id];
        if m.through <= slice { return (self.pos[id], self.rot[id]); }
        let unused = (m.through - slice) as f32 / 240.0;
        let fraction = 1.0 - unused / m.last_pose_dt;
        let (position, rotation) = m.driven_rate.origin;
        let p = position + (self.pos[id] - position) * fraction;
        let q = if rotation == self.rot[id] { rotation } else { rotation.slerp(self.rot[id], fraction).normalize() };
        (p, q)
    }

    pub fn integrate_pose(&mut self, id: BodyId, dt: f32) {
        self.integrate_pose_from(id, self.pos[id], dt, dt);
    }

    pub fn integrate_pose_from(&mut self, id: BodyId, origin: Vec3, position_dt: f32, dt: f32) {
        self.meta[id].last_pose_dt = position_dt;
        if self.meta[id].driven_rate.ceiling.is_some_and(|limit| limit != 0) {
            self.meta[id].driven_rate.origin = (origin, self.rot[id]);
        }
        self.pos[id] = if self.meta[id].activity.vertical().is_some() && matches!(self.meta[id].flight_shape, super::FlightShape::Ball { .. }) {
            // ball-scale-face resolves the two position writes separately.
            // On a large sphere a one-ulp displacement changes the next normal.
            origin + self.correction.linear[id] * position_dt + self.velocity.linear[id] * position_dt
        } else {
            origin + (self.velocity.linear[id] + self.correction.linear[id]) * position_dt
        };
        let spin = self.velocity.spin[id];
        if let Some(width) = self.meta[id].yaw_width.take() {
            if width != 0 { self.pos[id] = self.rider_centre(id, self.pos[id], self.rot_mat[id]); }
            if spin.y != 0.0 && width != 0 {
                let axes = crate::world::gravity::in_solver::turn_basis(self.rot_mat[id], spin, dt * width as f32);
                self.orientation_axes(id, Quat::from_mat3(&axes).normalize(), axes);
            }
            self.place_shapes(id);
            return;
        }
        if self.meta[id].contact && self.meta[id].driven_rate.ceiling == Some(4) && !self.meta[id].constrained && self.meta[id].single_pair
            && matches!(self.meta[id].flight_shape, super::FlightShape::Cube { .. })
            && self.correction.spin[id] != Vec3::ZERO {
            // Penetration recovery rotates the incoming angular momentum.
            // The contact impulse is already in world space. A cube's
            // scalar inertia cancels in this change of basis.
            let pose = physical_turn(self.correction.spin[id] * dt);
            let incoming = self.before_contact_forces.spin[id];
            let outgoing = spin + (pose * incoming - incoming);
            self.velocity.spin[id] = outgoing;
            self.rotate(id, physical_turn(outgoing * dt) * pose);
            self.place_shapes(id);
            return;
        }
        let scaled = (spin + self.correction.spin[id]) * dt;
        // The fine, half and coarse spin measurements are for independent
        // drives. Coupled positional rows use the exponential map throughout.
        let independent = self.meta[id].driven_rate.ceiling.is_some_and(|limit| limit != 0);
        let rotation = |v| if independent { physical_turn(v) } else { Quat::from_scaled_axis(v) };
        let mut turn = rotation(scaled);
        if turn != Quat::IDENTITY {
            let mut momentum = self.momentum(id);
            if self.meta[id].constrained && !self.meta[id].contact {
                if self.correction.spin[id] == Vec3::ZERO {
                    turn = momentum_turn(spin, momentum, self.inv_inertia[id], dt, turn);
                } else {
                    // In articulation-frames the pose correction rotates the already projected spin.
                    // Subtract the ordinary physical rotation, which conserves world momentum.
                    let physical = rotation(spin * dt);
                    let correction = turn * physical.conjugate();
                    momentum = correction * momentum;
                }
            }
            self.rotate(id, turn);
            self.velocity.spin[id] = self.inv_inertia[id] * momentum;
        }
        self.place_shapes(id);
    }

    pub fn orientation(&mut self, id: BodyId, rotation: Quat) {
        self.orientation_axes(id, rotation, Mat3::from_quat(rotation));
    }

    #[doc(hidden)]
    pub fn orientation_axes(&mut self, id: BodyId, rotation: Quat, r: Mat3) {
        self.rot[id] = rotation;
        self.rot_mat[id] = r;
        self.inv_inertia[id] = r * self.local_inverse[id] * r.transpose();
    }

}
