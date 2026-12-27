//! What the crate `kinds` has of `world::gravity`, which itself is in `motion`

use super::*;
use crate::reflection::ClassId;
use glam::Affine3A;
use glam::Mat3;
use glam::Quat;
use glam::Vec3;
use rbx_dom_weak::types::Variant;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::rc::Rc;

/// Names and classes, resolved once at install.
#[doc(hidden)]
pub struct Setup {
    #[doc(hidden)]
    pub anchored: NameId,
    #[doc(hidden)]
    pub can_collide: NameId,
    #[doc(hidden)]
    pub cframe: NameId,
    #[doc(hidden)]
    pub velocity: NameId,
    #[doc(hidden)]
    pub gravity: NameId,
    #[doc(hidden)]
    pub streaming: Option<NameId>,
    #[doc(hidden)]
    pub radius: Option<NameId>,
    #[doc(hidden)]
    pub character: Option<NameId>,
    #[doc(hidden)]
    pub primary_part: Option<NameId>,
    #[doc(hidden)]
    pub focus: Option<NameId>,
    #[doc(hidden)]
    pub mesh_id: Option<NameId>,
    #[doc(hidden)]
    pub size: Option<NameId>,
    #[doc(hidden)]
    pub initial_size: Option<NameId>,
    #[doc(hidden)]
    pub mesh_part: Option<ClassId>,
    #[doc(hidden)]
    pub base_part: ClassId,
    #[doc(hidden)]
    pub world_root: ClassId,
    #[doc(hidden)]
    pub workspace: ClassId,
    #[doc(hidden)]
    pub humanoid: Option<ClassId>,
    #[doc(hidden)]
    pub attachment: Option<ClassId>,
    /// Constraint, BodyMover: what pushes an assembly besides gravity
    #[doc(hidden)]
    pub movers: Vec<ClassId>,
    #[doc(hidden)]
    pub assembly_linear: Option<NameId>,
    #[doc(hidden)]
    pub assembly_angular: Option<NameId>,
    #[doc(hidden)]
    pub rot_velocity: Option<NameId>,
    #[doc(hidden)]
    pub material: Option<NameId>,
    #[doc(hidden)]
    pub custom_physical: Option<NameId>,
    /// What a part's MaterialVariant resolves through (derived::material_variant_properties).
    #[doc(hidden)]
    pub variant: Option<crate::derived::VariantNames>,
    #[doc(hidden)]
    pub massless: Option<NameId>,
    #[doc(hidden)]
    pub shape: Option<NameId>,
    /// Material defaults in the order returned by PhysicalProperties.new(material).
    #[doc(hidden)]
    pub materials: FxHashMap<EnumItemId, [f32; 6]>,
    #[doc(hidden)]
    pub ball: Option<EnumItemId>,
    #[doc(hidden)]
    pub cylinder: Option<EnumItemId>,
    #[doc(hidden)]
    pub wedge_shape: Option<EnumItemId>,
    #[doc(hidden)]
    pub corner_shape: Option<EnumItemId>,
    #[doc(hidden)]
    pub wedge_part: Option<ClassId>,
    #[doc(hidden)]
    pub corner_part: Option<ClassId>,
}

// Values for the DOM parts that have published motion. Page the slot index so a late-created loose
// part in a large static scene needs just one page. Live values themselves remain dense.
const PART_PAGE: usize = 128;

#[derive(Default)]
#[doc(hidden)]
pub struct PartMap<T> {
    pages: Vec<Option<Box<[u32; PART_PAGE]>>>,
    rows: Vec<(InstanceId, T)>,
}

impl<T> PartMap<T> {
    fn index(&self, id: &InstanceId) -> Option<usize> {
        let slot = id.index as usize;
        let page = self.pages.get(slot / PART_PAGE)?.as_deref()?;
        let row = page[slot % PART_PAGE].checked_sub(1)? as usize;
        (self.rows[row].0 == *id).then_some(row)
    }

    #[doc(hidden)]
    pub fn get(&self, id: &InstanceId) -> Option<&T> { self.index(id).map(|row| &self.rows[row].1) }
    #[doc(hidden)]
    pub fn contains_key(&self, id: &InstanceId) -> bool { self.index(id).is_some() }
    #[doc(hidden)]
    pub fn is_empty(&self) -> bool { self.rows.is_empty() }
    #[doc(hidden)]
    pub fn len(&self) -> usize { self.rows.len() }
    #[doc(hidden)]
    pub fn keys(&self) -> impl Iterator<Item = &InstanceId> { self.rows.iter().map(|(id, _)| id) }

    #[doc(hidden)]
    pub fn remove(&mut self, id: &InstanceId) -> Option<T> {
        let row = self.index(id)?;
        let slot = id.index as usize;
        self.pages[slot / PART_PAGE].as_mut()?[slot % PART_PAGE] = 0;
        let (_, value) = self.rows.swap_remove(row);
        if let Some((moved, _)) = self.rows.get(row) {
            let slot = moved.index as usize;
            self.pages[slot / PART_PAGE].as_mut().expect("live part page")[slot % PART_PAGE] = row as u32 + 1;
        }
        Some(value)
    }
}

impl<T: Default> PartMap<T> {
    #[doc(hidden)]
    pub fn get_or_default(&mut self, id: InstanceId) -> &mut T {
        let slot = id.index as usize;
        let page = slot / PART_PAGE;
        if page >= self.pages.len() { self.pages.resize_with(page + 1, || None); }
        let page = self.pages[page].get_or_insert_with(|| Box::new([0; PART_PAGE]));
        let index = &mut page[slot % PART_PAGE];
        if *index == 0 {
            self.rows.push((id, T::default()));
            *index = self.rows.len() as u32;
        }
        let (owner, value) = &mut self.rows[*index as usize - 1];
        if *owner != id {
            *owner = id;
            *value = T::default();
        }
        value
    }

    #[doc(hidden)]
    pub fn insert(&mut self, id: InstanceId, value: T) { *self.get_or_default(id) = value; }
}

/// The free-fall state of one engine (in [`State`]).
#[derive(Default)]
pub struct Gravity {
    #[doc(hidden)]
    pub setup: Option<Rc<Setup>>,
    // The last unshared CFrame removed by write-back. Script and recorder snapshots retain their own values.
    #[doc(hidden)]
    pub frame_spare: Option<Rc<Variant>>,
    /// Whether the parts already in the Workspace at the first step have been listed
    #[doc(hidden)]
    pub scanned: bool,
    /// Whether the last simulation step found nothing to drop or fly ([`idle`])
    #[doc(hidden)]
    pub still: bool,
    /// Unanchored parts that entered the Workspace, in order (checked each step)
    #[doc(hidden)]
    pub loose: Vec<InstanceId>,
    #[doc(hidden)]
    pub listed: FxHashSet<InstanceId>,
    /// Each falling part's assembly linear velocity and world spin. Presence marks its first step complete.
    #[doc(hidden)]
    pub flight: PartMap<(Vec3, Vec3)>,
    /// Falling parts something else moved too (a script's CFrame write, a joint carrying them)
    #[doc(hidden)]
    pub steered: PartMap<()>,
    /// While the step writes its own moves
    #[doc(hidden)]
    pub stepping: bool,
    /// Player:AddReplicationFocus, in order, scoped to the player that requested each part.
    #[doc(hidden)]
    pub added: Vec<(InstanceId, InstanceId)>,
    /// Server: the places Player:RequestStreamAroundAsync named, by player, with the frame each stops being a focus
    #[doc(hidden)]
    pub requested: Vec<(InstanceId, Vec3, u64)>,
    /// Falling parts whose assembly started about a focus (held to its reach)
    #[doc(hidden)]
    pub bounded: PartMap<()>,
    /// Impulses applied since the last step, by part: linear (ApplyImpulse) and angular
    #[doc(hidden)]
    pub impulses: PartMap<PendingImpulse>,
    /// Each part's own motion, as a client's physics body keeps it: the velocity of its position and the spin. A velocity write
    /// sets its assembly root's ([`assign`]), a simulation step each part's it moves ([`fly`]); none reads zero. An assembly reads its
    /// motion from its root's, so a part that leaves its root's assembly, or becomes its assembly's root, takes what its own body
    /// holds ([`assemblies_changed`])
    #[doc(hidden)]
    pub bodies: PartMap<(Vec3, Vec3)>,
    /// The parts whose velocities, spin or body are not all zero (world/joints.rs `motion` follows whether there is any)
    #[doc(hidden)]
    pub moving: PartMap<()>,
    /// The parts a client works out again at the next read of where one is or how it moves ([`placed_read`]), and why: [`STALE_STEP`]
    /// (a simulation step moved its assembly), [`STALE_MOTION`] (a velocity write, a join, a split or a re-root changed its assembly's
    /// motion, so its body may not hold it)
    #[doc(hidden)]
    pub stale: PartMap<u8>,
    /// Reusable per-step scratch buffers ([`step`])
    #[doc(hidden)]
    pub step_candidates: Vec<InstanceId>,
    #[doc(hidden)]
    pub step_visited: Vec<(u32, u32)>,
    #[doc(hidden)]
    pub step_epoch: u32,
    #[doc(hidden)]
    pub step_humanoid: FxHashMap<InstanceId, bool>,
    #[doc(hidden)]
    pub step_gone: Vec<InstanceId>,
    #[doc(hidden)]
    pub step_foci: Vec<Focus>,
    #[doc(hidden)]
    pub step_spheres: Vec<(Vec3, f32)>,
}

/// A part a simulation step moved: its place and motion are worked out again at its next placed read ([`Gravity::stale`])
#[doc(hidden)]
pub const STALE_STEP: u8 = 1;

impl Gravity {
    /// Whether the physics step is currently publishing moves.
    #[inline]
    #[doc(hidden)]
    pub fn is_stepping(&self) -> bool {
        self.stepping
    }

    /// As while a step is under way.
    #[doc(hidden)]
    pub fn set_stepping(&mut self, on: bool) {
        self.stepping = on;
    }

    /// Whether physics has moved a part.
    pub fn moved(&self, id: InstanceId) -> bool {
        self.flight.contains_key(&id)
    }

    /// Whether a part physics moves was also moved by something else since.
    pub fn steered(&self, id: InstanceId) -> bool {
        self.steered.contains_key(&id)
    }
}

/// A replication focus and how far its streamed area holds an assembly's bounding sphere.
#[doc(hidden)]
pub struct Focus {
    #[doc(hidden)]
    pub at: Vec3,
    /// An assembly starting with its bounding sphere about this focus simulates while its centre's
    /// distance plus its radius stays within this
    #[doc(hidden)]
    pub reach: f32,
    /// Player:AddReplicationFocus's: an assembly clear of it starts while its centre is within the
    /// target radius (the character's and Player.ReplicationFocus's start within `reach`)
    #[doc(hidden)]
    pub added: bool,
}

impl Gravity {
    /// Repeated publication often sees all four tables in the same insertion
    /// order. Match every full id first: placed reads remove stale entries,
    /// and a slot can be reused after a destruction.
    #[inline]
    #[doc(hidden)]
    pub fn repeat_move(&mut self, part: InstanceId, velocity: Vec3, linear: Vec3, spin: Vec3) -> bool {
        if spin == Vec3::ZERO && velocity == Vec3::ZERO { return false; }
        let Some(i) = self.flight.index(&part) else { return false };
        let Some((id, body)) = self.bodies.rows.get_mut(i) else { return false };
        if *id != part || self.moving.rows.get(i) != Some(&(part, ())) { return false; }
        let Some((id, bits)) = self.stale.rows.get_mut(i) else { return false };
        if *id != part { return false; }
        self.flight.rows[i].1 = (linear, if spin == Vec3::ZERO { Vec3::ZERO } else { spin });
        *body = (velocity, spin);
        *bits = STALE_STEP;
        true
    }

    #[doc(hidden)]
    pub fn record_flight(&mut self, part: InstanceId, linear: Vec3, spin: Vec3) {
        self.flight.insert(part, (linear, if spin == Vec3::ZERO { Vec3::ZERO } else { spin }));
    }

    #[doc(hidden)]
    pub fn left_flight(&mut self, part: InstanceId) {
        self.flight.remove(&part);
        self.bounded.remove(&part);
    }

    /// Drops entries no longer in `listed` from `loose`, keeping order. Called from `instance_freed` once dead entries reach half
    /// of `loose` (including when `listed` empties, keeping `loose.is_empty() == listed.is_empty()`) and after a step that dropped some.
    #[doc(hidden)]
    pub fn compact_loose(&mut self) {
        if self.listed.is_empty() {
            self.loose.clear();
        } else if self.loose.len() != self.listed.len() {
            let listed = &self.listed;
            self.loose.retain(|part| listed.contains(part));
            debug_assert_eq!(self.loose.len(), self.listed.len());
        }
    }
}

/// A free assembly's spin decays this much a second: 0.99913 a 60 Hz frame (notes/macro flyprobe.luau: a 2-stud cube spun at
/// 6 rad/s read 5.995, 5.990, 5.903 and 5.800 at its 2nd, 3rd, 20th and 40th frames).
const SPIN_DECAY: f32 = 0.05222;

/// A free body's spin damping in a physical step, the same as a contact step's. Unverified: it was fitted to a Studio 0.749
/// simulator probe from before 2026-12-17, which is not an allowed source.
#[doc(hidden)]
pub fn physical_spin_damping(dt: f32) -> f32 { (-0.051295 * dt).exp() }

/// The smallest extent a primitive part's mass properties count along each axis: "Size dimensions below 0.05 will be
/// physically simulated as if the part's dimensions are 0.05, while visual rendering preserves the actual size" (BasePart.Size's
/// reference page). So a Block, Ball, Cylinder, WedgePart or CornerWedgePart 0.001 to 0.02 studs thick, on one axis or all
/// three, has the Mass, GetMass, AssemblyMass, centre of mass and AngularAccelerationToTorque of the same part 0.05 thick:
/// a 0.001 x 1 x 1 plastic cylinder weighs 0.0274889357, a 0.005 cube 8.75e-5. Size itself reads back unchanged.
#[doc(hidden)]
pub const MASS_MIN_SIZE: f32 = 0.05;

/// Scale the unit-density primitive's second moments about its centre, then recover its principal moments.
/// Studio 0.747 events/inertia: a 2×4×6 brick gives 207.9999847, 159.9999847 and 79.99999237.
/// Both torque conversions and an explosion's first angular impulse use these moments.
#[doc(hidden)]
pub fn scaled_inertia(unit: Vec3, size: Vec3) -> Vec3 {
    if size == Vec3::ONE { return unit; }
    let half_trace = (unit.x + unit.y + unit.z) * 0.5;
    let second = (Vec3::splat(half_trace) - unit) * size * size;
    Vec3::new(second.y + second.z, second.x + second.z, second.x + second.y) * (size.x * size.y * size.z)
}

/// What an assembly's turn starts from in [`flight_steps`], with no twist: its inverse inertia and its momentum. The spin it starts
/// with is their product and not the spin it had: the round trip is part of the step.
#[doc(hidden)]
pub fn flight_momentum(body: &Body, spin: Vec3) -> Option<(Mat3, Vec3)> {
    let inverse = finite_inverse_inertia(body.inertia)?;
    // (the zero is the twist's: it clears a -0)
    Some((inverse, body.inertia * spin + Vec3::ZERO))
}
#[doc(hidden)]
pub type MassParts = Vec<(Affine3A, Vec3, f32, Mat3)>;

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct PendingImpulse {
    #[doc(hidden)]
    pub linear: Vec3,
    #[doc(hidden)]
    pub angular: Vec3,
    #[doc(hidden)]
    pub blast_angular: Vec3,
}

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Input {
    #[doc(hidden)]
    pub linear: Vec3,
    #[doc(hidden)]
    pub spin: Vec3,
    #[doc(hidden)]
    pub push: Vec3,
    #[doc(hidden)]
    pub twist: Vec3,
    #[doc(hidden)]
    pub blast_twist: Vec3,
    #[doc(hidden)]
    pub first: bool,
    /// A SkateboardPlatform whose Steer controller turns it (physics::skateboard).
    #[doc(hidden)]
    pub steering: bool,
}

/// State of a single freely moving part on the rigid solver's physical clock.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct SinglePartFlight {
    #[doc(hidden)]
    pub centre: Vec3,
    #[doc(hidden)]
    pub mass: f32,
    #[doc(hidden)]
    pub isotropic_moment: Option<f32>,
    /// Stored world orientation for a freely spinning isotropic body.
    #[doc(hidden)]
    pub basis: Option<Mat3>,
    /// Principal moments and their initial world axes. Invert the local
    /// tensor once, so an axial spin keeps the same inertia as the body turns.
    #[doc(hidden)]
    pub principal: Option<(Vec3, Mat3)>,
    #[doc(hidden)]
    pub centred: bool,
}

/// The body's own forces: the acceleration in place of gravity for the step's turn and velocity, and the angular impulse of a
/// SkateboardPlatform's Steer for the turn, the spin at the start of the step and its length.
#[doc(hidden)]
pub fn flight_steps<const RIGID: bool>(input: Input, body: Option<Body>,
    (mut gravity, mut steer): (impl FnMut(Quat, Vec3) -> Vec3, impl FnMut(Quat, Vec3, f32) -> Option<Vec3>),
    part: Option<SinglePartFlight>, drift: &mut FlightDrift,
    aero: Option<super::super::aero::Flight<'_>>, mut next: impl FnMut(Vec3, Vec3, Vec3, Quat) -> Option<(f32, f32)>) -> (Motion, Vec3, Vec3) {
    let Input { mut linear, spin, push, twist, mut blast_twist, steering, .. } = input;
    // (an aerodynamic body turns under its torque whether or not it started spinning)
    let wants_spin = spin != Vec3::ZERO || twist != Vec3::ZERO || blast_twist != Vec3::ZERO || aero.is_some() || steering;
    if let Some(body) = &body && push != Vec3::ZERO && body.mass > 0.0 {
        linear += push / body.mass;
    }
    // (an assembly with no inertia to turn, all of it Massless, does not spin)
    let isolated = drift.rotation.is_some();
    let moment = part.and_then(|p| p.isotropic_moment);
    let axes = part.and_then(|p| p.principal).and_then(|(d, axes)| {
        // Expand by X. The cofactor roundoff survives in principal-axis
        // damping even though the product would cancel in exact arithmetic.
        let cof = Vec3::new(d.y * d.z, d.z * d.x, d.x * d.y);
        let det = d.x * cof.x;
        if !det.is_normal() || det <= 0.0 { return None; }
        let inverse = cof * det.recip();
        inverse.is_finite().then_some((axes, Mat3::from_diagonal(d), Mat3::from_diagonal(inverse)))
    });
    let inverse = body.as_ref().filter(|_| wants_spin).and_then(|body| {
        if isolated && let Some(i) = moment { finite_inverse_inertia(Mat3::from_diagonal(Vec3::splat(i))) }
        else if let Some((r, _, inv)) = axes { Some(r * inv * r.transpose()) }
        else if RIGID { finite_inverse_inertia(body.inertia) }
        else { (body.inertia.determinant().abs() > 1e-12).then(|| body.inertia.inverse()) }
    });
    let turning = body.as_ref().filter(|_| inverse.is_some());
    let inverse = inverse.unwrap_or(Mat3::ZERO);
    let mut momentum = turning.map(|body| body.inertia * spin + twist).unwrap_or(Vec3::ZERO);
    let plain_scalar = moment.is_some() && turning.is_some();
    // A fluid-forced body carries its angular velocity from step to step and takes the aero torque through the
    // world inverse inertia (unverified in Studio: fitted to recordings removed in 59575c969).
    // Carrying its world momentum with an explicit turn instead
    // turns any torque along a thin rod into spin about its tiny long-axis inertia: 0.4x12x0.4 rod-spin reached
    // 850 rad/s by frame 9.
    let scalar_spin = plain_scalar || (aero.is_some() && turning.is_some());
    let mut free_spin = spin;
    let initial_linear = linear;
    let mut angular_kick = if (scalar_spin || isolated) && twist != Vec3::ZERO { inverse * twist } else { Vec3::ZERO };
    let initial_spin = if turning.is_some() && blast_twist != Vec3::ZERO { inverse * (momentum + blast_twist) }
        else if scalar_spin || isolated { free_spin + angular_kick } else if turning.is_some() { inverse * momentum } else { Vec3::ZERO };
    let mut prior_spin = initial_spin;

    // The 5.6-mass cube in both world-roots takes distinguishes force * dt * inverse mass
    // from g * dt at gravity 24. At gravity 196.2 the same order retains all seed/spinning-cube velocities.
    let origin = part.map_or(drift.start, |p| p.centre);
    let mass = part.map(|p| (p.mass, p.mass.recip()));
    let mut position = origin;
    let mut basis = part.and_then(|p| p.basis);
    let mut previous_basis = basis;
    let mut turn = Quat::IDENTITY;
    let spin_at = |turn: Quat, momentum: Vec3| {
        let rotation = Mat3::from_quat(turn);
        rotation * (inverse * (rotation.transpose() * momentum))
    };
    let tensors = |turn: Quat, body: &Body| {
        let r = Mat3::from_quat(turn);
        let (r, local, inv) = axes.map_or((r, body.inertia, inverse), |(base, i, j)| (r * base, i, j));
        (r * local * r.transpose(), r * inv * r.transpose())
    };
    while let Some((h, overlap)) = next(linear, prior_spin, position, turn) {
        let step_linear = linear;
        if overlap > 0.0 {
            // Studio interpolates between the two rounded physical poses. The
            // earlier gravity and damping impulses still span the whole old step.
            let fraction = 1.0 - overlap / drift.dt;
            position = drift.start + (position - drift.start) * fraction;
            if let (Some(start), Some(end)) = (previous_basis, basis) {
                let from = Quat::from_mat3(&start);
                let to = Quat::from_mat3(&end);
                basis = Some(Mat3::from_quat(from.slerp(to, fraction).normalize()));
            }
            // A large spin can cross a half turn. Interpolate the two poses
            // along their short arc without undoing the angular impulse.
            if let Some(previous) = drift.rotation {
                let end = turn;
                if previous != turn { turn = previous.slerp(turn, fraction).normalize(); }
                if let Some(i) = moment {
                    free_spin = (free_spin * i) * inverse.x_axis.x;
                } else if let Some(body) = turning {
                    // The previous impulse is complete. Reproject its momentum
                    // through the inverse inertia of the interpolated pose.
                    free_spin = tensors(turn, body).1 * (tensors(end, body).0 * free_spin);
                }
            } else if prior_spin != Vec3::ZERO {
                turn = (Quat::from_scaled_axis(-prior_spin * overlap) * turn).normalize();
            }
        }
        previous_basis = basis;
        *drift = FlightDrift { start: position, rotation: isolated.then_some(turn), dt: h };
        let g = gravity(turn, linear);
        linear += gravity_delta(g, h, mass);
        // Aerodynamics (world/aero.rs): implicit, at the velocities this step ends with.
        let mut aero_impulse = (Vec3::ZERO, Vec3::ZERO);
        if let Some(flight) = &aero {
            let rotation = Mat3::from_quat(turn) * flight.start_rot;
            let centre = flight.start_centre + (position - origin);
            let rho = flight.air.density_at(centre.y);
            let wind = flight.air.wind_at(centre.y);
            let world_inverse = if turning.is_some() { let r = Mat3::from_quat(turn); r * inverse * r.transpose() } else { Mat3::ZERO };
            let end_spin = if turning.is_none() { Vec3::ZERO } else if scalar_spin {
                free_spin + angular_kick
            } else {
                let factor = (-SPIN_DECAY * h).exp();
                spin_at(turn, momentum * factor + blast_twist)
            };
            let (buoyancy, lift) = flight.body.buoyancy(rotation, g, rho);
            let inverse_mass = flight.mass.recip();
            // Shielding (aero.rs) acts at the step's starting state, outside the implicit solve.
            let shielded = flight.shield && flight.body.is_shielded();
            let lagged = shielded && super::super::aero::shield_lag_enabled();
            let loss = if lagged {
                let (f, t) = flight.body.shield_loss(rotation, step_linear, prior_spin, wind, rho);
                (f * h, t * h)
            } else { (Vec3::ZERO, Vec3::ZERO) };
            for _ in 0..12 {
                let (v, w) = (linear + aero_impulse.0 * inverse_mass, end_spin + world_inverse * aero_impulse.1);
                let (force, torque) = if shielded && !lagged { flight.body.evaluate(rotation, v, w, wind, rho) }
                    else { flight.body.evaluate_unshielded(rotation, v, w, wind, rho) };
                let impulse = ((force + buoyancy) * h + loss.0, (torque + lift) * h + loss.1);
                let settled = (impulse.0 - aero_impulse.0).length() <= 1e-7 * impulse.0.length().max(1e-12)
                    && (impulse.1 - aero_impulse.1).length() <= 1e-7 * impulse.1.length().max(1e-12);
                aero_impulse = impulse;
                if settled { break; }
            }
            linear += aero_impulse.0 * inverse_mass;
        }
        position += linear * h;
        if let Some(body) = turning {
            // (a SkateboardPlatform's Steer torque, from the spin at the start of the step, enters after the damping)
            let steer = steer(turn, prior_spin, h);
            // Preserve the matrix inverse and multiplication order even for
            // isotropic inertia. Studio's rates for cubes of densities 0.7 and 1
            // differ by two float32 steps at both 240 Hz and 60 Hz.
            let factor = if isolated && let Some(i) = moment {
                (0.95_f32.powf(h) * inverse.x_axis.x) * i
            } else if isolated { 0.95_f32.powf(h) }
            else if scalar_spin {
                // Keep the coupled flight predictor's existing calibration.
                if h == 1.0 / 240.0 { f32::from_bits(0x3f7ff1fd) }
                else if h == 1.0 / 120.0 { f32::from_bits(0x3f7fe3fd) }
                else if h == 1.0 / 60.0 { f32::from_bits(0x3f7fc7fd) }
                else { physical_spin_damping(h) }
            }
            else { (-SPIN_DECAY * h).exp() };
            // Damp, then add the pending impulse, then turn: one order for both turn methods.
            let omega = if isolated && !scalar_spin {
                let (inertia, inv) = tensors(turn, body);
                free_spin = ((inv * factor) * inertia) * free_spin + std::mem::take(&mut angular_kick);
                momentum = inertia * free_spin;
                free_spin
            } else if scalar_spin {
                free_spin = free_spin * factor + std::mem::take(&mut angular_kick);
                if let Some(impulse) = steer {
                    let rotation = Mat3::from_quat(turn);
                    free_spin += rotation * (inverse * (rotation.transpose() * impulse));
                }
                if aero_impulse.1 != Vec3::ZERO {
                    let r = Mat3::from_quat(turn);
                    free_spin += r * inverse * r.transpose() * aero_impulse.1;
                }
                free_spin
            } else {
                momentum *= factor;
                if let Some(impulse) = steer { momentum += impulse; }
                // Studio 0.747 events/explosion-joints: the first impulse enters after damping.
                if blast_twist != Vec3::ZERO { momentum += std::mem::take(&mut blast_twist); }
                momentum += aero_impulse.1;
                spin_at(turn, momentum)
            };
            prior_spin = omega;
            let speed = omega.length();
            if speed > 0.0 {
                if let Some(r) = &mut basis { *r = in_solver::turn_basis(*r, omega, h); }
                if let Some((basis, local, _)) = axes {
                    let moments = Vec3::new(local.x_axis.x, local.y_axis.y, local.z_axis.z);
                    if let Some((delta, end)) = in_solver::principal_turn(Mat3::from_quat(turn) * basis, moments, omega, h) {
                        turn = (delta * turn).normalize();
                        free_spin = end;
                        prior_spin = end;
                        continue;
                    }
                }
                // A free isotropic body turns by the same amount with
                // CanCollide on and off (the sleep-free spin lanes).
                let mut delta = if isolated || RIGID && plain_scalar && g == Vec3::ZERO { in_solver::physical_turn(omega * h) }
                    else { Quat::from_axis_angle(omega / speed, speed * h) };
                if isolated && !scalar_spin {
                    let world_inverse = tensors(turn, body).1;
                    delta = in_solver::momentum_turn(omega, momentum, world_inverse, h, delta);
                }
                turn = (delta * turn).normalize();
                if isolated && !scalar_spin && omega.cross(momentum) != Vec3::ZERO {
                    free_spin = tensors(turn, body).1 * momentum;
                    prior_spin = free_spin;
                }
            }
        }
    }
    let omega = if scalar_spin || isolated && turning.is_some() { free_spin + angular_kick }
        else if turning.is_some() { spin_at(turn, momentum) } else { Vec3::ZERO };
    let moved = position - origin;
    // A callback with no angular start still lets a part settle its old
    // orientation. Publishing the input basis again would undo that change.
    let basis = basis.filter(|_| turn != Quat::IDENTITY);
    let single_pose = part.filter(|p| p.centred && (!wants_spin || basis.is_some()) && position.is_finite())
        .map(|_| (position, basis));
    let centre = turning.map(|body| body.centre);
    (Motion { linear, omega, moved, single_pose, turn, centre }, initial_linear, initial_spin)
}

#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub enum Dispatch {
    Ordered,
    Quiet,
    Check,
}
