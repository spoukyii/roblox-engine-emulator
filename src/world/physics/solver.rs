use std::cmp::Reverse;
mod face;
mod patch;
mod spheres;
use glam::{Mat3, Vec3, Vec4};
use super::ldl::{Direct, SymbolPool};
use super::{Substep, body::{Bodies, Velocities}, broad::Pair, collide::{Manifold, Shape}, contact::{Cache, Contacts, Impulse}, island::Islands, parallel, rows::{Jacobian, Row}};

// Changing contact math:
// Any change to contact setup, restitution, friction, compliance, or PGS update order must stay
// bit-identical across every copy below (or route new contact rules to the general path first by
// setting `GENERAL`, then vectorize once behavior settles):
//   1. Point build:    `PairBuild::build_point_scalar`,
//                      `simd_x86::{sse2,avx2}::push_pair_points_both`,
//                      `simd_x86::{sse2,avx2}::push_pair_points_one`.
//   2. Warm start:     `apply_warm_pair`, `simd_x86::{sse2,avx2}::apply_warm_pairs`.
//   3. Velocity solve: `solve_pair_general`, `simd_x86::{sse2,avx2}::solve_vel_pair_inline!`
//                      (both `PairMode::BothDyn` transposed and one-body direct arms).
//   4. Position solve: `solve_pos_pair_general`, `simd_x86::{sse2,avx2}::solve_pos_pair_inline!`
//                      (both `PairMode::BothDyn` and one-body direct arms).
//   5. Sweep drivers:  `simd_x86::{sse2,avx2}::{solve_vel_gated,solve_vel_ungated,solve_pos_gated,solve_pos_ungated}`
//                      and non-x86 `solve_vel_scalar` / `solve_pos_scalar`.
// Guarding test: `rigid_physics_simd_matches_scalar_on_random_nan_denormals_and_edge_lengths`
// checks the scalar oracle, non-x86 scalar drivers, SSE2, and AVX2 bit-for-bit across random,
// subnormal, `-0.0`, `1e18` inverse inertia, `±Inf`, `NaN`, and `len = 0..=4` inputs.

// The contact shell and PGS sweep count are solver parameters. Separated points enforce a non-crossing velocity.
#[doc(hidden)]
pub const MARGIN: f32 = 0.0;
// Studio 0.747: overlaps from 0.001 to 8 studs resolve to min(initial depth, 0.05) at zero gravity.
#[doc(hidden)]
pub const SLOP: f32 = 0.05;
// Studio 0.747 overlap: over starting depths of 0.1–8 studs, one recovery retains 0.335 of the excess.
#[doc(hidden)]
pub const RECOVERY: f32 = 1.0 - 0.335;
// Ten ordinary 60 Hz impacts in two seed/ball-drop takes recovered this fraction of the excess.
#[doc(hidden)]
pub const COARSE_RECOVERY: f32 = 0.942305;
#[doc(hidden)]
pub const SWEEPS: usize = 12;
#[doc(hidden)]
pub const POSITION_SWEEPS: usize = 4;
// Studio 0.747 rebound-threshold: at four elasticities a ball against a face rebounds at 1.000, never at 0.999 studs/s.
const BOUNCE_SPEED: f32 = 1.0;
const CONTACT_COMPLIANCE: f32 = 1.0 / 999.0;

pub(crate) const DYN_A: u8 = 1;
pub(crate) const DYN_B: u8 = 2;
const ZERO_A: u8 = 4;
const ZERO_B: u8 = 8;
pub(crate) const SOFT: u8 = 16;
pub(crate) const GENERAL: u8 = 32;
const MODE_BITS: u8 = DYN_A | DYN_B | ZERO_A | ZERO_B;
pub(crate) const MODE_A_ONLY: u8 = DYN_A | ZERO_B;
pub(crate) const MODE_B_ONLY: u8 = ZERO_A | DYN_B;
pub(crate) const MODE_BOTH_DYN: u8 = DYN_A | DYN_B;
pub(crate) const UNVERIFIED: u32 = u32::MAX;
const PAIR_GATE_THRESHOLD: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PairMode {
    BothDyn,
    AOnly,
    BOnly,
    General,
}

/// Derive fast-path dispatch from the `DYN`/`ZERO` bits plus explicit `GENERAL`/`SOFT` flags so
/// unrelated metadata bits never silently disable the fast path and compliant/special pairs always
/// route to `solve_pair_general`.
#[inline(always)]
pub(crate) fn pair_mode(flags: u8) -> PairMode {
    if flags & (GENERAL | SOFT) != 0 {
        return PairMode::General;
    }
    match flags & MODE_BITS {
        MODE_BOTH_DYN => PairMode::BothDyn,
        MODE_A_ONLY => PairMode::AOnly,
        MODE_B_ONLY => PairMode::BOnly,
        _ => PairMode::General,
    }
}

#[doc(hidden)]
pub fn contact_speed(closing: f32, gravity_step: f32, elasticity: f32) -> f32 {
    // Studio 0.747 rebound-cutoff and seed/ball-drop: a centered contact retains 0.001 of the
    // incoming speed after gravity. The elastic impulse uses the speed before the gravity update.
    restitution_target(closing, closing - gravity_step, elasticity)
}

fn restitution_target(closing: f32, before: f32, elasticity: f32) -> f32 {
    let residual = 0.001 * closing.min(0.0);
    if before <= -BOUNCE_SPEED { residual - 0.999 * elasticity * before } else { residual }
}

#[inline(always)]
fn compliant_delta(error: f32, impulse: f32, softness: f32) -> f32 {
    if softness == 0.0 { error } else { error - softness * impulse }
}

#[inline(always)]
fn softened_mass(mass: f32, fraction: f32) -> (f32, f32) {
    if fraction > 0.0 && fraction.is_finite() && mass > 0.0 {
        let softness = fraction / mass;
        ((mass.recip() + softness).recip(), softness)
    } else {
        (mass, 0.0)
    }
}

/// 32-byte aligned interleaved body velocity (`[lin.x, lin.y, lin.z, 0, spin.x, spin.y, spin.z, 0]`).
/// Packs two bodies per 64-byte cache line (1,000 bodies = 32 KB, L1D-resident) and feeds aligned
/// 128-bit SIMD loads/stores directly.
#[repr(C, align(32))]
#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct BodyVel {
    #[doc(hidden)]
    pub lin: Vec4,
    #[doc(hidden)]
    pub spin: Vec4,
}

impl BodyVel {
    #[inline(always)]
    #[doc(hidden)]
    pub fn from_vecs(lin: Vec3, spin: Vec3) -> Self {
        Self { lin: Vec4::new(lin.x, lin.y, lin.z, 0.0), spin: Vec4::new(spin.x, spin.y, spin.z, 0.0) }
    }
}

#[doc(hidden)]
pub struct ExternalEquation {
    #[doc(hidden)]
    pub row: Row,
    pub(super) response: [Jacobian; 2],
    #[doc(hidden)]
    pub mass: f32,
    flags: u8,
    #[doc(hidden)]
    pub softness: f32,
    pub(super) mobile: [bool; 2],
    pub(super) root: crate::InstanceId,
    pub(super) dt: f32,
    #[doc(hidden)]
    pub position_impulse: f32,
    position_response: PositionResponse,
}

#[derive(Clone, Copy)]
enum PositionResponse {
    Physical([f32; 2]),
    Joint { scales: [f32; 2], mass: f32, softness: f32 },
}

impl ExternalEquation {
    #[doc(hidden)]
    pub fn new(mut row: Row, bodies: &Bodies, dt: f32) -> Self {
        row.position_target = row.position_target.filter(|target| target.is_finite());
        let [a, b] = row.bodies;
        let dyn_a = bodies.inv_mass[a] != 0.0;
        let dyn_b = bodies.inv_mass[b] != 0.0 && a != b;
        let mut flags = 0u8;
        let mut response = [Jacobian::default(); 2];
        let mut denominator = 0.0;
        if dyn_a {
            flags |= DYN_A;
            response[0] = Jacobian {
                linear: row.jacobian[0].linear * bodies.inv_mass[a],
                angular: bodies.inv_inertia[a] * row.jacobian[0].angular,
            };
            denominator += row.jacobian[0].linear.dot(response[0].linear) + row.jacobian[0].angular.dot(response[0].angular);
        } else if !(row.jacobian[0].linear.is_finite() && row.jacobian[0].angular.is_finite()) {
            denominator += f32::NAN;
        } else if bodies.velocity.linear[a] == Vec3::ZERO && bodies.velocity.spin[a] == Vec3::ZERO {
            flags |= ZERO_A;
        }
        if dyn_b {
            flags |= DYN_B;
            response[1] = Jacobian {
                linear: row.jacobian[1].linear * bodies.inv_mass[b],
                angular: bodies.inv_inertia[b] * row.jacobian[1].angular,
            };
            denominator += row.jacobian[1].linear.dot(response[1].linear) + row.jacobian[1].angular.dot(response[1].angular);
        } else if a == b {
            flags |= ZERO_B;
        } else if !(row.jacobian[1].linear.is_finite() && row.jacobian[1].angular.is_finite()) {
            denominator += f32::NAN;
        } else if bodies.velocity.linear[b] == Vec3::ZERO && bodies.velocity.spin[b] == Vec3::ZERO {
            flags |= ZERO_B;
        }
        let mass = if denominator > 0.0 { denominator.recip() } else { 0.0 };
        let (mass, softness) = softened_mass(mass, row.compliance);
        let mobile = row.bodies.map(|id| bodies.inv_mass[id] > 0.0);
        let [first, second] = row.bodies.map(|id| bodies.meta[id].root);
        let root = match mobile { [true, true] => first.min(second), [false, true] => second, _ => first };
        let scales = row.bodies.map(|id| bodies.meta[id].joint_pose_scale);
        let mut equation = Self { row, response, mass, flags, softness, mobile, root, dt, position_impulse: 0.0, position_response: PositionResponse::Physical(scales) };
        // Equality blocks choose their pose mass together in Direct::factor. A one-sided stop solves alone.
        if equation.row.joint_pose_mass && !equation.bilateral() { equation.use_joint_pose_mass(); }
        equation
    }

    #[inline]
    pub(super) fn bilateral(&self) -> bool {
        self.mass > 0.0 && self.row.min_impulse == f32::NEG_INFINITY && self.row.max_impulse == f32::INFINITY
    }

    #[inline]
    #[doc(hidden)]
    pub fn speed(&self, velocity: &Velocities) -> f32 {
        let [a, b] = self.row.bodies;
        let [ja, jb] = &self.row.jacobian;
        match self.flags & (ZERO_A | ZERO_B) {
            ZERO_B => ja.linear.dot(velocity.linear[a]) + ja.angular.dot(velocity.spin[a]),
            ZERO_A => jb.linear.dot(velocity.linear[b]) + jb.angular.dot(velocity.spin[b]),
            _ => ja.linear.dot(velocity.linear[a]) + ja.angular.dot(velocity.spin[a])
                + jb.linear.dot(velocity.linear[b]) + jb.angular.dot(velocity.spin[b]),
        }
    }

    #[inline]
    #[doc(hidden)]
    pub fn apply(&self, delta: f32, velocity: &mut Velocities) {
        self.apply_response(delta, velocity, self.response);
    }

    #[inline]
    fn apply_response(&self, delta: f32, velocity: &mut Velocities, response: [Jacobian; 2]) {
        if delta == 0.0 || self.mass == 0.0 { return; }
        let [a, b] = self.row.bodies;
        let [ra, rb] = &response;
        if self.flags & DYN_A != 0 {
            velocity.linear[a] += ra.linear * delta;
            velocity.spin[a] += ra.angular * delta;
        }
        if self.flags & DYN_B != 0 {
            velocity.linear[b] += rb.linear * delta;
            velocity.spin[b] += rb.angular * delta;
        }
    }

    #[doc(hidden)]
    pub fn needs_joint_pose_mass(&self) -> bool {
        if !self.row.joint_pose_mass || self.row.position_target.is_none() { return false; }
        if self.row.midpoint_axis != 0 { return true; }
        let (PositionResponse::Physical(scales) | PositionResponse::Joint { scales, .. }) = self.position_response;
        (self.mobile == [true; 2] && scales[0] != scales[1]) || self.response.iter().any(|r| r.angular != Vec3::ZERO)
    }

    fn joint_response(&self, end: usize, scale: f32) -> Jacobian {
        // Studio 0.747 rod-offset-pose-fit: four densities and five endpoint offsets.
        // The pose inertia response has 0.05 times the translational mass scaling.
        Jacobian { linear: self.response[end].linear * scale, angular: self.response[end].angular * (0.05 * scale) }
    }

    #[doc(hidden)]
    pub fn use_joint_pose_mass(&mut self) {
        let PositionResponse::Physical(scales) = self.position_response else { return };
        if self.row.position_target.is_none() { return; }
        let mut denominator = 0.0;
        for (end, (&scale, axis)) in scales.iter().zip(&self.row.jacobian).enumerate() {
            let response = self.joint_response(end, scale);
            denominator += axis.linear.dot(response.linear) + axis.angular.dot(response.angular);
        }
        let (mass, softness) = softened_mass(if denominator > 0.0 { denominator.recip() } else { 0.0 }, self.row.compliance);
        self.position_response = PositionResponse::Joint { scales, mass, softness };
    }

    pub(super) fn pose_response(&self, end: usize) -> Jacobian {
        match self.position_response {
            PositionResponse::Joint { scales, .. } => self.joint_response(end, scales[end]),
            _ => self.response[end],
        }
    }

    #[doc(hidden)]
    pub fn pose_mass(&self) -> (f32, f32) {
        match self.position_response {
            PositionResponse::Physical(_) => (self.mass, self.softness),
            PositionResponse::Joint { mass, softness, .. } => (mass, softness),
        }
    }

    #[doc(hidden)]
    pub fn pose_softness(&self) -> f32 { self.pose_mass().1 }

    pub(super) fn apply_pose(&self, delta: f32, correction: &mut Velocities) {
        match self.position_response {
            PositionResponse::Physical(_) => self.apply(delta, correction),
            _ => self.apply_response(delta, correction, [self.pose_response(0), self.pose_response(1)]),
        }
    }

    #[doc(hidden)]
    #[inline]
    fn set(&mut self, impulse: f32, velocity: &mut Velocities) -> (bool, bool) {
        let old = self.row.impulse;
        let delta = impulse - old;
        if !delta.is_finite() { return (false, false); }
        self.row.impulse = impulse;
        self.apply(delta, velocity);
        (impulse.to_bits() != old.to_bits(), delta != 0.0)
    }

    #[doc(hidden)]
    #[inline]
    fn residual(&self, velocity: &Velocities) -> f32 {
        compliant_delta(self.row.target - self.speed(velocity), self.row.impulse, self.softness)
    }

    #[doc(hidden)]
    #[inline]
    fn trial(&self, velocity: &Velocities) -> f32 {
        self.row.impulse + self.residual(velocity) * self.mass
    }

    #[doc(hidden)]
    #[inline]
    fn solve(&mut self, velocity: &mut Velocities) -> (bool, bool) {
        self.set(self.trial(velocity).clamp(self.row.min_impulse, self.row.max_impulse), velocity)
    }

    #[doc(hidden)]
    pub fn solve_position(&mut self, correction: &mut Velocities) -> bool {
        let Some(target) = self.row.position_target.filter(|_| self.mass > 0.0) else { return false };
        let (mass, softness) = self.pose_mass();
        let residual = target - self.speed(correction) - softness * self.position_impulse;
        let next = (self.position_impulse + residual * mass).clamp(self.row.min_impulse, self.row.max_impulse);
        let delta = next - self.position_impulse;
        if !delta.is_finite() { return false; }
        self.position_impulse = next;
        self.apply_pose(delta, correction);
        delta != 0.0
    }

    #[inline(always)]
    fn speed_packed(&self, vel: &[BodyVel]) -> f32 {
        let [a, b] = self.row.bodies;
        let [ja, jb] = &self.row.jacobian;
        match self.flags & (ZERO_A | ZERO_B) {
            ZERO_B => ja.linear.dot(vel[a].lin.truncate()) + ja.angular.dot(vel[a].spin.truncate()),
            ZERO_A => jb.linear.dot(vel[b].lin.truncate()) + jb.angular.dot(vel[b].spin.truncate()),
            _ => ja.linear.dot(vel[a].lin.truncate()) + ja.angular.dot(vel[a].spin.truncate())
                + jb.linear.dot(vel[b].lin.truncate()) + jb.angular.dot(vel[b].spin.truncate()),
        }
    }

    #[inline(always)]
    fn apply_response_packed(&self, delta: f32, vel: &mut [BodyVel], response: [Jacobian; 2]) {
        if delta == 0.0 || self.mass == 0.0 { return; }
        let [a, b] = self.row.bodies;
        let [ra, rb] = &response;
        if self.flags & DYN_A != 0 {
            let l = vel[a].lin.truncate() + ra.linear * delta;
            let s = vel[a].spin.truncate() + ra.angular * delta;
            vel[a] = BodyVel::from_vecs(l, s);
        }
        if self.flags & DYN_B != 0 {
            let l = vel[b].lin.truncate() + rb.linear * delta;
            let s = vel[b].spin.truncate() + rb.angular * delta;
            vel[b] = BodyVel::from_vecs(l, s);
        }
    }

    #[inline(always)]
    #[doc(hidden)]
    pub fn apply_packed(&self, delta: f32, vel: &mut [BodyVel]) {
        self.apply_response_packed(delta, vel, self.response);
    }

    #[inline(always)]
    fn apply_pose_packed(&self, delta: f32, corr: &mut [BodyVel]) {
        match self.position_response {
            PositionResponse::Physical(_) => self.apply_packed(delta, corr),
            _ => self.apply_response_packed(delta, corr, [self.pose_response(0), self.pose_response(1)]),
        }
    }

    #[inline(always)]
    fn set_packed(&mut self, impulse: f32, vel: &mut [BodyVel]) -> (bool, bool) {
        let old = self.row.impulse;
        let delta = impulse - old;
        if !delta.is_finite() { return (false, false); }
        self.row.impulse = impulse;
        self.apply_packed(delta, vel);
        (impulse.to_bits() != old.to_bits(), delta != 0.0)
    }

    #[inline(always)]
    fn residual_packed(&self, vel: &[BodyVel]) -> f32 {
        compliant_delta(self.row.target - self.speed_packed(vel), self.row.impulse, self.softness)
    }

    #[inline(always)]
    fn trial_packed(&self, vel: &[BodyVel]) -> f32 {
        self.row.impulse + self.residual_packed(vel) * self.mass
    }

    #[inline(always)]
    #[doc(hidden)]
    pub fn solve_packed(&mut self, vel: &mut [BodyVel]) -> (bool, bool) {
        self.set_packed(self.trial_packed(vel).clamp(self.row.min_impulse, self.row.max_impulse), vel)
    }

    #[inline(always)]
    #[doc(hidden)]
    pub fn solve_position_packed(&mut self, corr: &mut [BodyVel]) -> bool {
        let Some(target) = self.row.position_target.filter(|_| self.mass > 0.0) else { return false };
        let (mass, softness) = self.pose_mass();
        let residual = target - self.speed_packed(corr) - softness * self.position_impulse;
        let next = (self.position_impulse + residual * mass).clamp(self.row.min_impulse, self.row.max_impulse);
        let delta = next - self.position_impulse;
        if !delta.is_finite() { return false; }
        self.position_impulse = next;
        self.apply_pose_packed(delta, corr);
        delta != 0.0
    }
}

#[inline]
fn invalidate_ends(equation: &ExternalEquation, versions: &mut Option<(&mut [u32], &mut u32)>) {
    if let Some((bodies, version)) = versions {
        for (id, flag) in equation.row.bodies.into_iter().zip([DYN_A, DYN_B]) {
            if equation.flags & flag != 0 {
                **version += 1;
                bodies[id] = **version;
            }
        }
    }
}

/// The last sweep leaves equality rows to the direct block. A change to a joint's
/// velocity or pose correction also invalidates contact gates at its dynamic ends.
#[inline]
fn sweep_scalar_packed<const POSE: bool>(
    rows: &mut [(usize, ExternalEquation)],
    vel: &mut [BodyVel],
    last: bool,
    versions: &mut Option<(&mut [u32], &mut u32)>,
) -> bool {
    let mut changed = false;
    for (_, equation) in rows {
        if last && equation.bilateral() { continue; }
        let (updated, wrote) = if POSE {
            let wrote = equation.solve_position_packed(vel);
            (wrote, wrote)
        } else {
            equation.solve_packed(vel)
        };
        changed |= updated;
        if wrote { invalidate_ends(equation, versions); }
    }
    changed
}

#[inline]
pub(crate) fn sweep_external_packed<const POSE: bool>(
    rows: &mut [(usize, ExternalEquation)],
    blocks: &[ImpulseBlock],
    vel: &mut [BodyVel],
    last: bool,
    mut versions: Option<(&mut [u32], &mut u32)>,
) -> bool {
    if POSE || blocks.is_empty() {
        return sweep_scalar_packed::<POSE>(rows, vel, last, &mut versions);
    }
    let mut changed = false;
    let mut start = 0;
    for block in blocks {
        changed |= sweep_scalar_packed::<false>(&mut rows[start..block.first], vel, last, &mut versions);
        let end = block.first + block.width;
        let group = &mut rows[block.first..end];
        let mut impulse = Vec3::ZERO;
        let mut residual = Vec3::ZERO;
        for (i, (_, equation)) in group.iter().enumerate() {
            impulse[i] = equation.row.impulse;
            residual[i] = equation.residual_packed(vel);
        }
        let radius = group[0].1.row.max_impulse;
        let free = impulse + block.inverse * residual;
        let bounded = if free.length_squared() > radius * radius {
            // Derive every component from the same point velocity before projecting.
            // In offset-cube-limits the X-only request also delivers positive Y
            // momentum. Normalizing the free block impulse gives too much Y.
            let mut trial = impulse;
            for (i, (_, equation)) in group.iter().enumerate() {
                trial[i] += equation.mass * residual[i];
            }
            trial.clamp_length_max(radius)
        } else {
            free
        };
        for (i, (_, equation)) in group.iter_mut().enumerate() {
            let (updated, wrote) = equation.set_packed(bounded[i], vel);
            changed |= updated;
            if wrote { invalidate_ends(equation, &mut versions); }
        }
        start = end;
    }
    changed | sweep_scalar_packed::<false>(&mut rows[start..], vel, last, &mut versions)
}

/// Studio 0.747 rigid-align-size: each axis uses the same fraction of the
/// three-dimensional trace, including the transverse axes of an elongated body.
#[doc(hidden)]
pub fn condition_midpoint_block(external: &mut [(usize, ExternalEquation)]) {
    let Some(block) = external.last_chunk_mut::<3>() else { return };
    let (first, head) = &block[0];
    if !block.iter().enumerate().all(|(i, (ordinal, eq))| *ordinal == *first + i
        && eq.row.midpoint_axis == i as u8 + 1 && eq.row.bodies == head.row.bodies
        && eq.row.mechanism == head.row.mechanism && eq.bilateral() && eq.row.position_target.is_some()) { return; }
    let mut kinetic = [0.0; 3];
    let mut pose = [0.0; 3];
    for (i, (_, eq)) in block.iter().enumerate() {
        let PositionResponse::Physical(scales) = eq.position_response else { return };
        for (end, scale) in scales.into_iter().enumerate() {
            let j = eq.row.jacobian[end];
            let r = eq.response[end];
            let linear = j.linear.dot(r.linear);
            let angular = j.angular.dot(r.angular);
            kinetic[i] += linear + angular;
            pose[i] += scale * (linear + 0.05 * angular);
        }
    }
    let kinetic_softness = kinetic.iter().sum::<f32>() * (1e-5 / 3.0);
    let pose_softness = pose.iter().sum::<f32>() * (0.001 / 3.0);
    if !(kinetic_softness > 0.0 && pose_softness > 0.0 && kinetic_softness.is_finite() && pose_softness.is_finite()) { return; }
    for (i, (_, eq)) in block.iter_mut().enumerate() {
        let PositionResponse::Physical(scales) = eq.position_response else { unreachable!() };
        eq.mass = (kinetic[i] + kinetic_softness).recip();
        eq.softness = kinetic_softness;
        eq.row.use_joint_pose_mass();
        eq.position_response = PositionResponse::Joint { scales, mass: (pose[i] + pose_softness).recip(), softness: pose_softness };
    }
}

// A resting face with axial relative motion and a centered resultant has a uniform pressure solution.
// Solve its one normal degree of freedom without introducing a corner-order torque. Keep all four
// feature impulses so a translating, tilting or externally driven face resumes its ordinary rows.
// Three standing-stack takes leave the upper cubes in free fall for the first three frames.
// A fresh, unloaded face acquires a normal impulse only after relative motion compresses it.
fn unloaded_face(bodies: &Bodies, [a, b]: [usize; 2], manifold: &Manifold) -> bool {
    // A drive on a different body can share this anchored floor. Its
    // presence cannot load this face, even when the other drive is
    // emitted as general rows instead of an independent motor.
    if manifold.len != 4 || [a, b].into_iter().any(|id| bodies.inv_mass[id] > 0.0 && bodies.meta[id].constrained) { return false; }
    let incoming = |id: usize, other: usize| {
        if bodies.inv_mass[other] == 0.0 && bodies.inv_mass[id] > 0.0 && bodies.meta[id].first {
            (bodies.meta[id].last_linear, bodies.meta[id].last_spin)
        } else {
            (bodies.velocity.linear[id], bodies.velocity.spin[id])
        }
    };
    let (va, wa) = incoming(a, b);
    let (vb, wb) = incoming(b, a);
    if wa != Vec3::ZERO || wb != Vec3::ZERO { return false; }
    if va != vb {
        // The surface velocity of a conveyor is tangential. It does
        // not load a newborn block until the first normal approach.
        let (fixed, part) = if bodies.inv_mass[a] == 0.0 { (a, b) } else { (b, a) };
        if bodies.inv_mass[fixed] != 0.0 || !bodies.meta[part].first || bodies.meta[part].last_linear != Vec3::ZERO
            || manifold.normal.y.abs() != 1.0 || (va - vb).dot(manifold.normal) != 0.0 { return false; }
    }
    let extent = bodies.pos[a].abs().max(bodies.pos[b].abs()).dot(manifold.normal.abs()).max(1.0);
    manifold.points.iter().all(|p| p.depth <= 2.0 * f32::EPSILON * extent)
}

#[derive(Clone, Copy)]
struct FaceResultant {
    at: Vec3,
    corners: u8,
}

fn centered_face(bodies: &Bodies, ends: [usize; 2], manifold: &Manifold) -> Option<FaceResultant> {
    let [a, b] = ends;
    // A previous rider can mark an anchored floor constrained. Its reaction has no
    // effect on the floor's motion. A constraint on a mobile end can change the load.
    if manifold.len != 4 || ends.iter().any(|&id| bodies.velocity.spin[id] != Vec3::ZERO
        || bodies.inv_mass[id] > 0.0 && bodies.meta[id].constrained)
        || (bodies.velocity.linear[b] - bodies.velocity.linear[a]).cross(manifold.normal) != Vec3::ZERO
    {
        return None;
    }
    let first = manifold.points[0];
    if manifold.points[1..].iter().any(|p| p.depth != first.depth) { return None; }
    let center = first.pos + manifold.points[1..].iter().map(|p| p.pos - first.pos).sum::<Vec3>() * 0.25;
    let aligned = |at: Vec3| ends.iter().all(|&id| bodies.inv_mass[id] == 0.0
        || (at - bodies.pos[id]).cross(manifold.normal) == Vec3::ZERO);
    if aligned(center) { return Some(FaceResultant { at: center, corners: 0b1111 }); }

    // Adjacent soles of an upright compound can each support its COM at their shared edge.
    // Equal reactions at its two ends then have zero moment, just like a centered face.
    let moving = match (bodies.inv_mass[a] == 0.0, bodies.inv_mass[b] == 0.0) {
        (true, false) => b,
        (false, true) => a,
        _ => return None,
    };
    if bodies.meta[moving].shapes.len() < 2 { return None; }
    let com = bodies.pos[moving];
    let projected = com + manifold.normal * (first.pos - com).dot(manifold.normal);
    for i in 0..4 {
        for j in i + 1..4 {
            let from = manifold.points[i].pos;
            let edge = manifold.points[j].pos - from;
            let midpoint = from + edge * 0.5;
            if midpoint.distance_squared(projected) <= edge.length_squared() * f32::EPSILON.powi(2) {
                return Some(FaceResultant { at: projected, corners: (1 << i) | (1 << j) });
            }
        }
    }
    None
}

/// 64-byte (one cache line) colliding pair header shared across 1..=4 contiguous manifold points.
/// `normal_friction`, `t1_inva`, and `t2_invb` are 16-byte aligned `Vec4`s loaded directly via
/// single `movaps`/`vmovaps` instructions.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct ContactPair {
    pub(crate) normal_friction: Vec4, // [n.x, n.y, n.z, friction]
    pub(crate) t1_inva: Vec4,         // [t1.x, t1.y, t1.z, inv_ma]
    pub(crate) t2_invb: Vec4,         // [t2.x, t2.y, t2.z, inv_mb]
    pub(crate) a: u32,
    pub(crate) b: u32,
    #[doc(hidden)]
    pub point_start: u32,
    #[doc(hidden)]
    pub len: u8,
    pub(crate) flags: u8,
    pub(crate) _pad: [u8; 2],
}

#[derive(Clone, Copy)]
pub(crate) enum SavedFeatures {
    Consecutive(u8),
    EqualShares(u8),
}

/// Cold per-pair metadata used to write impulses back to their original manifold features.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct PairSave {
    pub(crate) pair: u32,
    pub(crate) features: SavedFeatures,
}

/// 176-byte 16-byte-aligned manifold contact point.
/// - For `MODE_BOTH_DYN`, `SOFT`, and general pairs:
///   `*_ang_j_xy = [ja.x, jb.x, ja.y, jb.y]`, `*_ang_r_xy = [ra.x, rb.x, ra.y, rb.y]`,
///   `*_ang_zr = [ja.z, jb.z, ra.z, rb.z]` (packed for 4-wide transposed `[la, lb, sa, sb]` SIMD).
/// - For `MODE_A_ONLY` / `MODE_B_ONLY` (always non-soft):
///   `*_ang_j_xy = [j.x, j.y, j.z, 0.0]`, `*_ang_r_xy = [r.x, r.y, r.z, 0.0]` (`*_ang_zr` unread,
///   enabling zero-transpose 4-instruction velocity updates and 33% less memory traffic).
/// - On rigid pairs (`flags & SOFT == 0`), both tangents share the coupled isotropic effective mass
///   `t_mass` and `n_softness == t_softness == 0.0`. On compliant sliding impacts (`flags & SOFT != 0`),
///   `t_mass` / `t_softness` apply to `t1` while `t2` is zero (`t1_mass == 0.0`).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct ContactPoint {
    #[doc(hidden)]
    pub n_ang_j_xy: Vec4,
    #[doc(hidden)]
    pub n_ang_r_xy: Vec4,
    #[doc(hidden)]
    pub n_ang_zr: Vec4,
    #[doc(hidden)]
    pub n_target: f32,
    #[doc(hidden)]
    pub n_mass: f32,
    #[doc(hidden)]
    pub n_impulse: f32,
    #[doc(hidden)]
    pub n_softness: f32,
    #[doc(hidden)]
    pub t0_ang_j_xy: Vec4,
    #[doc(hidden)]
    pub t1_ang_j_xy: Vec4,
    #[doc(hidden)]
    pub t0_ang_zr: Vec4,
    #[doc(hidden)]
    pub t1_ang_zr: Vec4,
    #[doc(hidden)]
    pub t0_ang_r_xy: Vec4,
    #[doc(hidden)]
    pub t1_ang_r_xy: Vec4,
    #[doc(hidden)]
    pub t_mass: f32,
    #[doc(hidden)]
    pub t_softness: f32,
    #[doc(hidden)]
    pub t_impulse: [f32; 2],
}

/// 32-byte (half cache line) header for split position-correction pairs (only pairs with at least one `bias > 0` point).
#[repr(C, align(32))]
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct PosPair {
    pub(crate) normal_inva: Vec4, // [n.x, n.y, n.z, inv_ma]
    pub(crate) inv_mb: f32,
    pub(crate) a: u32,
    pub(crate) b: u32,
    #[doc(hidden)]
    pub len: u8,
    pub(crate) flags: u8,
    pub(crate) _pad: [u8; 2],
}

/// 64-byte (one cache line) split position-correction point carrying the original unsoftened
/// `correction_mass` as `n_mass` and using the same `MODE_A_ONLY`/`MODE_B_ONLY` direct `Vec4` packing.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct PosPoint {
    #[doc(hidden)]
    pub n_ang_j_xy: Vec4,
    #[doc(hidden)]
    pub n_ang_r_xy: Vec4,
    #[doc(hidden)]
    pub n_ang_zr: Vec4,
    #[doc(hidden)]
    pub bias: f32,
    #[doc(hidden)]
    pub n_mass: f32,
    #[doc(hidden)]
    pub correction: f32,
    pub(crate) _pad: f32,
}

/// Compact 16-byte dirty-body gate checked once per colliding pair (skipping all 1..=4 points at once).
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct PairGate {
    pub(crate) a: u32,
    pub(crate) b: u32,
    pub(crate) va: u32,
    pub(crate) vb: u32,
}

const _: () = {
    assert!(std::mem::size_of::<BodyVel>() == 32);
    assert!(std::mem::size_of::<ContactPair>() == 64);
    assert!(std::mem::size_of::<ContactPoint>() == 176);
    assert!(std::mem::size_of::<PosPair>() == 32);
    assert!(std::mem::size_of::<PosPoint>() == 64);
    assert!(std::mem::size_of::<PairGate>() == 16);
};

#[inline(always)]
fn pack_ang(flags: u8, ja: Vec3, jb: Vec3, ra: Vec3, rb: Vec3) -> (Vec4, Vec4, Vec4) {
    match pair_mode(flags) {
        PairMode::AOnly => (Vec4::new(ja.x, ja.y, ja.z, 0.0), Vec4::new(ra.x, ra.y, ra.z, 0.0), Vec4::ZERO),
        PairMode::BOnly => (Vec4::new(jb.x, jb.y, jb.z, 0.0), Vec4::new(rb.x, rb.y, rb.z, 0.0), Vec4::ZERO),
        PairMode::BothDyn | PairMode::General => (
            Vec4::new(ja.x, jb.x, ja.y, jb.y),
            Vec4::new(ra.x, rb.x, ra.y, rb.y),
            Vec4::new(ja.z, jb.z, ra.z, rb.z),
        ),
    }
}

#[inline(always)]
fn unpack_ang_a(j_xy: Vec4, zr: Vec4) -> Vec3 {
    Vec3::new(j_xy.x, j_xy.z, zr.x)
}

#[inline(always)]
fn unpack_ang_b(j_xy: Vec4, zr: Vec4) -> Vec3 {
    Vec3::new(j_xy.y, j_xy.w, zr.y)
}

#[inline(always)]
fn unpack_resp_a(r_xy: Vec4, zr: Vec4) -> Vec3 {
    Vec3::new(r_xy.x, r_xy.z, zr.z)
}

#[inline(always)]
fn unpack_resp_b(r_xy: Vec4, zr: Vec4) -> Vec3 {
    Vec3::new(r_xy.y, r_xy.w, zr.w)
}

/// Pair-invariant data hoisted once per colliding shape pair across up to 4 manifold contact points.
#[doc(hidden)]
pub struct PairBuild {
    pub(crate) i: usize,
    pub(crate) j: usize,
    pub(crate) inv_ma: f32,
    pub(crate) inv_mb: f32,
    pub(crate) normal: Vec3,
    pub(crate) t1: Vec3,
    pub(crate) t2: Vec3,
    pub(crate) n_lin_a: f32,
    pub(crate) n_lin_b: f32,
    pub(crate) t0_lin_a: f32,
    pub(crate) t0_lin_b: f32,
    pub(crate) t1_lin_a: f32,
    pub(crate) t1_lin_b: f32,
    pub(crate) lin_a_dot: f32,
    pub(crate) lin_b_dot: f32,
    pub(crate) spin_a: Vec3,
    pub(crate) spin_b: Vec3,
    pub(crate) friction: f32,
    pub(crate) elasticity: f32,
    pub(crate) normal_acceleration: f32,
    pub(crate) recovery: f32,
    pub(crate) dt: f32,
    pub(crate) pair: usize,
    pub(crate) flags: u8,
    axes_finite: bool,
}

impl PairBuild {
    #[inline(always)]
    #[doc(hidden)]
    pub fn new(
        bodies: &Bodies,
        [i, j]: [usize; 2],
        [normal, t1, t2]: [Vec3; 3],
        (friction, elasticity): (f32, f32),
        normal_acceleration: f32,
        recovery: f32,
        (dt, pair): (f32, usize),
    ) -> Self {
        let inv_ma = bodies.inv_mass[i];
        let inv_mb = bodies.inv_mass[j];
        let dyn_a = inv_ma != 0.0;
        let dyn_b = inv_mb != 0.0;
        let la = bodies.velocity.linear[i];
        let sa = bodies.velocity.spin[i];
        let lb = bodies.velocity.linear[j];
        let sb = bodies.velocity.spin[j];
        let mut flags = 0u8;
        if dyn_a {
            flags |= DYN_A;
        } else if la == Vec3::ZERO && sa == Vec3::ZERO {
            flags |= ZERO_A;
        }
        if dyn_b {
            flags |= DYN_B;
        } else if lb == Vec3::ZERO && sb == Vec3::ZERO {
            flags |= ZERO_B;
        }
        let neg_normal = -normal;
        let (n_lin_a, t0_lin_a, t1_lin_a) = if dyn_a {
            let neg_t1 = -t1;
            let neg_t2 = -t2;
            (neg_normal.dot(neg_normal * inv_ma), neg_t1.dot(neg_t1 * inv_ma), neg_t2.dot(neg_t2 * inv_ma))
        } else {
            (0.0, 0.0, 0.0)
        };
        let (n_lin_b, t0_lin_b, t1_lin_b) = if dyn_b {
            (normal.dot(normal * inv_mb), t1.dot(t1 * inv_mb), t2.dot(t2 * inv_mb))
        } else {
            (0.0, 0.0, 0.0)
        };
        let lin_a_dot = if flags & ZERO_A == 0 { neg_normal.dot(la) } else { 0.0 };
        let lin_b_dot = if flags & ZERO_B == 0 { normal.dot(lb) } else { 0.0 };
        let axes_finite = normal.is_finite() && t1.is_finite() && t2.is_finite();
        Self {
            i,
            j,
            inv_ma,
            inv_mb,
            normal,
            t1,
            t2,
            n_lin_a,
            n_lin_b,
            t0_lin_a,
            t0_lin_b,
            t1_lin_a,
            t1_lin_b,
            lin_a_dot,
            lin_b_dot,
            spin_a: sa,
            spin_b: sb,
            friction,
            elasticity,
            normal_acceleration,
            recovery,
            dt,
            pair,
            flags,
            axes_finite,
        }
    }

    /// Build one contact point using scalar arithmetic, preserving exact CORE `846d286a`
    /// compliance, isotropic tangent coupling, and restitution rules. Returns
    /// `(point, bias, correction_mass, flags, [n_ang_j, n_ang_r, t0_ang_j, t0_ang_r])`.
    #[inline(always)]
    fn build_point_scalar(
        &self,
        bodies: &Bodies,
        offsets: [Vec3; 2],
        depth: f32,
        warm: Impulse,
        impact_speed: Option<f32>,
        override_before: Option<f32>,
    ) -> (ContactPoint, f32, f32, u8, [[Vec3; 2]; 4]) {
        let dyn_a = self.flags & DYN_A != 0;
        let dyn_b = self.flags & DYN_B != 0;
        let ia = bodies.inv_inertia[self.i];
        let ib = bodies.inv_inertia[self.j];

        let axis_terms = |axis: Vec3, lin_a: f32, lin_b: f32| -> (Vec3, Vec3, Vec3, Vec3, f32) {
            let ja = offsets[0].cross(-axis);
            let jb = offsets[1].cross(axis);
            let mut denom = 0.0;
            let ra = if dyn_a {
                let r = ia * ja;
                denom += lin_a + ja.dot(r);
                r
            } else {
                Vec3::ZERO
            };
            let rb = if dyn_b {
                let r = ib * jb;
                denom += lin_b + jb.dot(r);
                r
            } else {
                Vec3::ZERO
            };
            let mass = if denom > 0.0 { denom.recip() } else { 0.0 };
            (ja, jb, ra, rb, mass)
        };

        let (n_ja, n_jb, n_ra, n_rb, mut n_mass) = axis_terms(self.normal, self.n_lin_a, self.n_lin_b);
        let (t0_ja, t0_jb, t0_ra, t0_rb, mut t0_mass) = axis_terms(self.t1, self.t0_lin_a, self.t0_lin_b);
        let (t1_ja, t1_jb, t1_ra, t1_rb, mut t1_mass) = axis_terms(self.t2, self.t1_lin_a, self.t1_lin_b);
        let mut flags = self.flags;
        let finite = self.axes_finite && offsets[0].is_finite() && offsets[1].is_finite();
        if !finite {
            flags = (flags & !(ZERO_A | ZERO_B)) | GENERAL;
            if !dyn_a || !dyn_b {
                n_mass = 0.0;
                t0_mass = 0.0;
                t1_mass = 0.0;
            }
        }

        let correction_mass = n_mass;
        let (n_mass, n_softness, t_mass, t_softness) = if impact_speed.is_some() {
            flags |= SOFT | GENERAL;
            let (n, ns) = softened_mass(n_mass, CONTACT_COMPLIANCE);
            let (t, ts) = softened_mass(t0_mass, CONTACT_COMPLIANCE);
            (n, ns, t, ts)
        } else {
            let cross = t0_ja.dot(t1_ra) + t0_jb.dot(t1_rb);
            let tangent = (t0_mass.recip().max(t1_mass.recip()) + cross.abs()).recip();
            (n_mass, 0.0, tangent, 0.0)
        };

        let closing = if finite {
            match flags & (ZERO_A | ZERO_B) {
                ZERO_B => self.lin_a_dot + n_ja.dot(self.spin_a),
                ZERO_A => self.lin_b_dot + n_jb.dot(self.spin_b),
                _ => ((self.lin_a_dot + n_ja.dot(self.spin_a)) + self.lin_b_dot) + n_jb.dot(self.spin_b),
            }
        } else {
            let la = bodies.velocity.linear[self.i];
            let lb = bodies.velocity.linear[self.j];
            (((-self.normal).dot(la) + n_ja.dot(self.spin_a)) + self.normal.dot(lb)) + n_jb.dot(self.spin_b)
        };

        let n_target = if let Some(speed) = impact_speed {
            -self.elasticity * speed
        } else if let Some(before) = override_before {
            restitution_target(closing, before, self.elasticity)
        } else if depth >= 0.0 {
            contact_speed(closing, self.normal_acceleration, self.elasticity)
        } else {
            depth / self.dt
        };
        let bias = (depth - SLOP).max(0.0) * self.recovery / self.dt;
        let (n_ang_j_xy, n_ang_r_xy, n_ang_zr) = pack_ang(flags, n_ja, n_jb, n_ra, n_rb);
        let (t0_ang_j_xy, t0_ang_r_xy, t0_ang_zr) = pack_ang(flags, t0_ja, t0_jb, t0_ra, t0_rb);
        let (t1_ang_j_xy, t1_ang_r_xy, t1_ang_zr) = pack_ang(flags, t1_ja, t1_jb, t1_ra, t1_rb);

        let pt = ContactPoint {
            n_ang_j_xy,
            n_ang_r_xy,
            n_ang_zr,
            n_target,
            n_mass,
            n_impulse: warm.normal,
            n_softness,
            t0_ang_j_xy,
            t1_ang_j_xy,
            t0_ang_zr,
            t1_ang_zr,
            t0_ang_r_xy,
            t1_ang_r_xy,
            t_mass,
            t_softness,
            t_impulse: [warm.tangent.dot(self.t1), warm.tangent.dot(self.t2)],
        };
        (pt, bias, correction_mass, flags, [[n_ja, n_jb], [n_ra, n_rb], [t0_ja, t0_jb], [t0_ra, t0_rb]])
    }
}

#[doc(hidden)]
pub struct GateState<'a> {
    #[doc(hidden)]
    pub gates: &'a mut Vec<PairGate>,
    #[doc(hidden)]
    pub body_ver: &'a mut [u32],
    #[doc(hidden)]
    pub ver: &'a mut u32,
}

/// Apply warm-start impulses for one pair in exact point order (`0..len`), loading/storing
/// body velocities once per pair and reusing pair-constant linear responses.
#[inline(always)]
#[doc(hidden)]
pub fn apply_warm_pair(pair: &ContactPair, points: &[ContactPoint], vel: &mut [BodyVel]) {
    let a = pair.a as usize;
    let b = pair.b as usize;
    let normal = pair.normal_friction.truncate();
    let t1 = pair.t1_inva.truncate();
    let t2 = pair.t2_invb.truncate();
    match pair_mode(pair.flags) {
        PairMode::AOnly => {
            let inv = pair.t1_inva.w;
            let rn = (-normal) * inv;
            let rt0 = (-t1) * inv;
            let rt1 = (-t2) * inv;
            let mut lin = vel[a].lin.truncate();
            let mut spin = vel[a].spin.truncate();
            let mut dirty = false;
            for pt in points {
                let dn = pt.n_impulse;
                let dt0 = pt.t_impulse[0];
                let dt1 = pt.t_impulse[1];
                if dn == 0.0 && dt0 == 0.0 && dt1 == 0.0 { continue; }
                dirty = true;
                if dn != 0.0 { lin += rn * dn; spin += pt.n_ang_r_xy.truncate() * dn; }
                if dt0 != 0.0 { lin += rt0 * dt0; spin += pt.t0_ang_r_xy.truncate() * dt0; }
                if dt1 != 0.0 { lin += rt1 * dt1; spin += pt.t1_ang_r_xy.truncate() * dt1; }
            }
            if dirty { vel[a] = BodyVel::from_vecs(lin, spin); }
        }
        PairMode::BOnly => {
            let inv = pair.t2_invb.w;
            let rn = normal * inv;
            let rt0 = t1 * inv;
            let rt1 = t2 * inv;
            let mut lin = vel[b].lin.truncate();
            let mut spin = vel[b].spin.truncate();
            let mut dirty = false;
            for pt in points {
                let dn = pt.n_impulse;
                let dt0 = pt.t_impulse[0];
                let dt1 = pt.t_impulse[1];
                if dn == 0.0 && dt0 == 0.0 && dt1 == 0.0 { continue; }
                dirty = true;
                if dn != 0.0 { lin += rn * dn; spin += pt.n_ang_r_xy.truncate() * dn; }
                if dt0 != 0.0 { lin += rt0 * dt0; spin += pt.t0_ang_r_xy.truncate() * dt0; }
                if dt1 != 0.0 { lin += rt1 * dt1; spin += pt.t1_ang_r_xy.truncate() * dt1; }
            }
            if dirty { vel[b] = BodyVel::from_vecs(lin, spin); }
        }
        PairMode::BothDyn | PairMode::General => {
            if pair.flags & DYN_A != 0 {
                let inv = pair.t1_inva.w;
                let rn = (-normal) * inv;
                let rt0 = (-t1) * inv;
                let rt1 = (-t2) * inv;
                let mut lin = vel[a].lin.truncate();
                let mut spin = vel[a].spin.truncate();
                let mut dirty = false;
                for pt in points {
                    let dn = pt.n_impulse;
                    let dt0 = pt.t_impulse[0];
                    let dt1 = pt.t_impulse[1];
                    if dn == 0.0 && dt0 == 0.0 && dt1 == 0.0 { continue; }
                    dirty = true;
                    if dn != 0.0 { lin += rn * dn; spin += unpack_resp_a(pt.n_ang_r_xy, pt.n_ang_zr) * dn; }
                    if dt0 != 0.0 { lin += rt0 * dt0; spin += unpack_resp_a(pt.t0_ang_r_xy, pt.t0_ang_zr) * dt0; }
                    if dt1 != 0.0 { lin += rt1 * dt1; spin += unpack_resp_a(pt.t1_ang_r_xy, pt.t1_ang_zr) * dt1; }
                }
                if dirty { vel[a] = BodyVel::from_vecs(lin, spin); }
            }
            if pair.flags & DYN_B != 0 {
                let inv = pair.t2_invb.w;
                let rn = normal * inv;
                let rt0 = t1 * inv;
                let rt1 = t2 * inv;
                let mut lin = vel[b].lin.truncate();
                let mut spin = vel[b].spin.truncate();
                let mut dirty = false;
                for pt in points {
                    let dn = pt.n_impulse;
                    let dt0 = pt.t_impulse[0];
                    let dt1 = pt.t_impulse[1];
                    if dn == 0.0 && dt0 == 0.0 && dt1 == 0.0 { continue; }
                    dirty = true;
                    if dn != 0.0 { lin += rn * dn; spin += unpack_resp_b(pt.n_ang_r_xy, pt.n_ang_zr) * dn; }
                    if dt0 != 0.0 { lin += rt0 * dt0; spin += unpack_resp_b(pt.t0_ang_r_xy, pt.t0_ang_zr) * dt0; }
                    if dt1 != 0.0 { lin += rt1 * dt1; spin += unpack_resp_b(pt.t1_ang_r_xy, pt.t1_ang_zr) * dt1; }
                }
                if dirty { vel[b] = BodyVel::from_vecs(lin, spin); }
            }
        }
    }
}

/// Scalar velocity pair solver handling all modes (used as cold fallback for compliant sliding
/// impacts / moving conveyors / non-finite Jacobians on x86_64, as primary kernel on non-x86_64,
/// and as bit-exact test oracle).
#[inline(never)]
#[doc(hidden)]
pub fn solve_pair_general(pair: &ContactPair, points: &mut [ContactPoint], vel: &mut [BodyVel]) -> (bool, bool) {
    let a = pair.a as usize;
    let b = pair.b as usize;
    let flags = pair.flags;
    let normal = pair.normal_friction.truncate();
    let friction = pair.normal_friction.w;
    let t1 = pair.t1_inva.truncate();
    let inv_ma = pair.t1_inva.w;
    let t2 = pair.t2_invb.truncate();
    let inv_mb = pair.t2_invb.w;

    let mode = pair_mode(flags);
    if matches!(mode, PairMode::AOnly | PairMode::BOnly) {
        let is_b = mode == PairMode::BOnly;
        let idx = if is_b { b } else { a };
        let inv = if is_b { inv_mb } else { inv_ma };
        let (n, tv0, tv1) = if is_b { (normal, t1, t2) } else { (-normal, -t1, -t2) };
        let rn = n * inv;
        let rt0 = tv0 * inv;
        let rt1 = tv1 * inv;
        let mut l = vel[idx].lin.truncate();
        let mut s = vel[idx].spin.truncate();
        let mut dirty = false;
        let mut changed_bits = 0u32;
        for pt in points {
            let old_n = pt.n_impulse;
            let speed_n = n.dot(l) + pt.n_ang_j_xy.truncate().dot(s);
            let next_n = (old_n + (pt.n_target - speed_n) * pt.n_mass).max(0.0);
            let dn = next_n - old_n;
            pt.n_impulse = next_n;
            if dn != 0.0 {
                dirty = true;
                l += rn * dn;
                s += pt.n_ang_r_xy.truncate() * dn;
            }
            changed_bits |= next_n.to_bits() ^ old_n.to_bits();

            let s0 = tv0.dot(l) + pt.t0_ang_j_xy.truncate().dot(s);
            let old0 = pt.t_impulse[0];
            let x = old0 + (0.0 - s0) * pt.t_mass;
            let s1 = tv1.dot(l) + pt.t1_ang_j_xy.truncate().dot(s);
            let old1 = pt.t_impulse[1];
            let y = old1 + (0.0 - s1) * pt.t_mass;
            let limit = friction * next_n;
            let len2 = x * x + y * y;
            let scale = if len2 > limit * limit { limit / len2.sqrt() } else { 1.0 };
            let next0 = x * scale;
            let next1 = y * scale;
            pt.t_impulse = [next0, next1];
            let d0 = next0 - old0;
            if d0 != 0.0 {
                dirty = true;
                l += rt0 * d0;
                s += pt.t0_ang_r_xy.truncate() * d0;
            }
            let d1 = next1 - old1;
            if d1 != 0.0 {
                dirty = true;
                l += rt1 * d1;
                s += pt.t1_ang_r_xy.truncate() * d1;
            }
            changed_bits |= (next0.to_bits() ^ old0.to_bits()) | (next1.to_bits() ^ old1.to_bits());
        }
        if dirty { vel[idx] = BodyVel::from_vecs(l, s); }
        return (changed_bits != 0 || dirty, dirty);
    }

    let soft = flags & SOFT != 0;
    let read_a = flags & ZERO_A == 0;
    let read_b = flags & ZERO_B == 0;
    let dyn_a = flags & DYN_A != 0;
    let dyn_b = flags & DYN_B != 0;
    let (mut la, mut sa) = if read_a { (vel[a].lin.truncate(), vel[a].spin.truncate()) } else { (Vec3::ZERO, Vec3::ZERO) };
    let (mut lb, mut sb) = if read_b { (vel[b].lin.truncate(), vel[b].spin.truncate()) } else { (Vec3::ZERO, Vec3::ZERO) };
    let rn_a = (-normal) * inv_ma;
    let rn_b = normal * inv_mb;
    let rt0_a = (-t1) * inv_ma;
    let rt0_b = t1 * inv_mb;
    let rt1_a = (-t2) * inv_ma;
    let rt1_b = t2 * inv_mb;
    let mut dirty = false;
    let mut changed_bits = 0u32;

    let speed_of = |axis: Vec3, ja: Vec3, jb: Vec3, la: Vec3, sa: Vec3, lb: Vec3, sb: Vec3| -> f32 {
        match flags & (ZERO_A | ZERO_B) {
            ZERO_B => (-axis).dot(la) + ja.dot(sa),
            ZERO_A => axis.dot(lb) + jb.dot(sb),
            _ => ((-axis).dot(la) + ja.dot(sa)) + axis.dot(lb) + jb.dot(sb),
        }
    };

    for pt in points {
        let old_n = pt.n_impulse;
        let speed_n = speed_of(normal, unpack_ang_a(pt.n_ang_j_xy, pt.n_ang_zr), unpack_ang_b(pt.n_ang_j_xy, pt.n_ang_zr), la, sa, lb, sb);
        let next_n = (old_n + compliant_delta(pt.n_target - speed_n, old_n, pt.n_softness) * pt.n_mass).max(0.0);
        let dn = next_n - old_n;
        pt.n_impulse = next_n;
        if dn != 0.0 {
            dirty = true;
            if dyn_a { la += rn_a * dn; sa += unpack_resp_a(pt.n_ang_r_xy, pt.n_ang_zr) * dn; }
            if dyn_b { lb += rn_b * dn; sb += unpack_resp_b(pt.n_ang_r_xy, pt.n_ang_zr) * dn; }
        }
        changed_bits |= next_n.to_bits() ^ old_n.to_bits();

        let s0 = speed_of(t1, unpack_ang_a(pt.t0_ang_j_xy, pt.t0_ang_zr), unpack_ang_b(pt.t0_ang_j_xy, pt.t0_ang_zr), la, sa, lb, sb);
        let old0 = pt.t_impulse[0];
        let x = old0 + compliant_delta(0.0 - s0, old0, pt.t_softness) * pt.t_mass;
        let s1 = speed_of(t2, unpack_ang_a(pt.t1_ang_j_xy, pt.t1_ang_zr), unpack_ang_b(pt.t1_ang_j_xy, pt.t1_ang_zr), la, sa, lb, sb);
        let old1 = pt.t_impulse[1];
        let t1_mass = if soft { 0.0 } else { pt.t_mass };
        let y = old1 + (0.0 - s1) * t1_mass;
        let limit = friction * next_n;
        let len2 = x * x + y * y;
        let scale = if len2 > limit * limit { limit / len2.sqrt() } else { 1.0 };
        let next0 = x * scale;
        let next1 = y * scale;
        pt.t_impulse = [next0, next1];
        let d0 = next0 - old0;
        if d0 != 0.0 {
            dirty = true;
            if dyn_a { la += rt0_a * d0; sa += unpack_resp_a(pt.t0_ang_r_xy, pt.t0_ang_zr) * d0; }
            if dyn_b { lb += rt0_b * d0; sb += unpack_resp_b(pt.t0_ang_r_xy, pt.t0_ang_zr) * d0; }
        }
        let d1 = next1 - old1;
        if d1 != 0.0 {
            dirty = true;
            if dyn_a { la += rt1_a * d1; sa += unpack_resp_a(pt.t1_ang_r_xy, pt.t1_ang_zr) * d1; }
            if dyn_b { lb += rt1_b * d1; sb += unpack_resp_b(pt.t1_ang_r_xy, pt.t1_ang_zr) * d1; }
        }
        changed_bits |= (next0.to_bits() ^ old0.to_bits()) | (next1.to_bits() ^ old1.to_bits());
    }

    if dirty {
        if dyn_a { vel[a] = BodyVel::from_vecs(la, sa); }
        if dyn_b { vel[b] = BodyVel::from_vecs(lb, sb); }
    }
    (changed_bits != 0 || dirty, dirty && (dyn_a || dyn_b))
}

/// Scalar position pair solver handling all modes (cold fallback on x86_64, primary on non-x86_64,
/// and bit-exact test oracle).
#[inline(never)]
#[doc(hidden)]
pub fn solve_pos_pair_general(pair: &PosPair, points: &mut [PosPoint], corr: &mut [BodyVel]) -> (bool, bool) {
    let a = pair.a as usize;
    let b = pair.b as usize;
    let flags = pair.flags;
    let normal = pair.normal_inva.truncate();
    let inv_ma = pair.normal_inva.w;
    let inv_mb = pair.inv_mb;

    let mode = pair_mode(flags);
    if matches!(mode, PairMode::AOnly | PairMode::BOnly) {
        let is_b = mode == PairMode::BOnly;
        let idx = if is_b { b } else { a };
        let n = if is_b { normal } else { -normal };
        let rn = n * if is_b { inv_mb } else { inv_ma };
        let mut l = corr[idx].lin.truncate();
        let mut s = corr[idx].spin.truncate();
        let mut dirty = false;
        let mut active_any = false;
        for pt in points {
            let speed = n.dot(l) + pt.n_ang_j_xy.truncate().dot(s);
            let old = pt.correction;
            let next = (old + (pt.bias - speed) * pt.n_mass).max(0.0);
            let delta = next - old;
            if delta != 0.0 || next.to_bits() != old.to_bits() {
                active_any = true;
                pt.correction = next;
                if delta != 0.0 {
                    dirty = true;
                    l += rn * delta;
                    s += pt.n_ang_r_xy.truncate() * delta;
                }
            }
        }
        if dirty { corr[idx] = BodyVel::from_vecs(l, s); }
        return (active_any, dirty);
    }

    let read_a = flags & ZERO_A == 0;
    let read_b = flags & ZERO_B == 0;
    let dyn_a = flags & DYN_A != 0;
    let dyn_b = flags & DYN_B != 0;
    let (mut la, mut sa) = if read_a { (corr[a].lin.truncate(), corr[a].spin.truncate()) } else { (Vec3::ZERO, Vec3::ZERO) };
    let (mut lb, mut sb) = if read_b { (corr[b].lin.truncate(), corr[b].spin.truncate()) } else { (Vec3::ZERO, Vec3::ZERO) };
    let rn_a = (-normal) * inv_ma;
    let rn_b = normal * inv_mb;
    let mut dirty = false;
    let mut active_any = false;

    for pt in points {
        let ja = unpack_ang_a(pt.n_ang_j_xy, pt.n_ang_zr);
        let jb = unpack_ang_b(pt.n_ang_j_xy, pt.n_ang_zr);
        let speed = match flags & (ZERO_A | ZERO_B) {
            ZERO_B => (-normal).dot(la) + ja.dot(sa),
            ZERO_A => normal.dot(lb) + jb.dot(sb),
            _ => ((-normal).dot(la) + ja.dot(sa)) + normal.dot(lb) + jb.dot(sb),
        };
        let old = pt.correction;
        let next = (old + (pt.bias - speed) * pt.n_mass).max(0.0);
        let delta = next - old;
        if delta != 0.0 || next.to_bits() != old.to_bits() {
            active_any = true;
            pt.correction = next;
            if delta != 0.0 {
                dirty = true;
                if dyn_a { la += rn_a * delta; sa += unpack_resp_a(pt.n_ang_r_xy, pt.n_ang_zr) * delta; }
                if dyn_b { lb += rn_b * delta; sb += unpack_resp_b(pt.n_ang_r_xy, pt.n_ang_zr) * delta; }
            }
        }
    }

    if dirty {
        if dyn_a { corr[a] = BodyVel::from_vecs(la, sa); }
        if dyn_b { corr[b] = BodyVel::from_vecs(lb, sb); }
    }
    (active_any, dirty && (dyn_a || dyn_b))
}

#[cfg(target_arch = "x86_64")]
#[doc(hidden)]
pub mod simd_x86 {
    macro_rules! impl_simd_kernels {
        ($mod_name:ident, $feature:literal) => {
            #[doc(hidden)]
            pub mod $mod_name {
                use std::arch::x86_64::*;
                use glam::{Vec3, Vec4};
                use super::super::{
                    Bodies, BodyVel, ContactOut, ContactPair, ContactPoint, DYN_A, DYN_B,
                    ExternalEquation, GENERAL, GateState, Impulse, ImpulseBlock, MODE_A_ONLY,
                    MODE_BOTH_DYN, MODE_B_ONLY, Manifold, PairBuild, PairGate, PairMode, PairSave, SavedFeatures,
                    PosPair, PosPoint, POSITION_SWEEPS, SLOP, SOFT, SWEEPS, UNVERIFIED,
                    contact_speed, pair_mode, solve_pair_general, solve_pos_pair_general,
                    sweep_external_packed,
                };

                #[inline(always)]
                fn v2m(v: Vec4) -> __m128 {
                    v.into()
                }

                #[inline(always)]
                fn m2v(m: __m128) -> Vec4 {
                    Vec4::from(m)
                }

                /// Exact left-to-right 3-lane dot product `((a.x*b.x) + (a.y*b.y)) + (a.z*b.z)`.
                #[inline]
                #[target_feature(enable = $feature)]
                fn dot3_exact(a: __m128, b: __m128) -> f32 {
                    let p = _mm_mul_ps(a, b);
                    let s01 = _mm_add_ss(p, _mm_shuffle_ps::<0x55>(p, p));
                    _mm_cvtss_f32(_mm_add_ss(s01, _mm_movehl_ps(p, p)))
                }

                /// Exact left-to-right reduction `((d[0] + d[2]) + d[1]) + d[3]` matching
                /// `((-axis).dot(la) + ja.dot(sa)) + axis.dot(lb) + jb.dot(sb)` bit-for-bit.
                #[inline]
                #[target_feature(enable = $feature)]
                fn reduce_both(d: __m128) -> f32 {
                    let d2 = _mm_movehl_ps(d, d);
                    let s02 = _mm_add_ss(d, d2);
                    let d1 = _mm_shuffle_ps::<0x55>(d, d);
                    let s021 = _mm_add_ss(s02, d1);
                    let d3 = _mm_shuffle_ps::<0xFF>(d, d);
                    _mm_cvtss_f32(_mm_add_ss(s021, d3))
                }

                /// Transpose `(vel[a].lin, vel[b].lin, vel[a].spin, vel[b].spin)` into
                /// `(vx, vy, vz)` with lane order `[la, lb, sa, sb]`.
                #[inline]
                #[target_feature(enable = $feature)]
                fn load_both(a: BodyVel, b: BodyVel) -> (__m128, __m128, __m128) {
                    let r0 = v2m(a.lin);
                    let r1 = v2m(b.lin);
                    let r2 = v2m(a.spin);
                    let r3 = v2m(b.spin);
                    let t0 = _mm_unpacklo_ps(r0, r1);
                    let t1 = _mm_unpackhi_ps(r0, r1);
                    let t2 = _mm_unpacklo_ps(r2, r3);
                    let t3 = _mm_unpackhi_ps(r2, r3);
                    let vx = _mm_movelh_ps(t0, t2);
                    let vy = _mm_movehl_ps(t2, t0);
                    let vz = _mm_movelh_ps(t1, t3);
                    (vx, vy, vz)
                }

                /// Inverse transpose of `[la, lb, sa, sb]` back into `(BodyVel, BodyVel)`.
                #[inline]
                #[target_feature(enable = $feature)]
                fn store_both(vx: __m128, vy: __m128, vz: __m128) -> (BodyVel, BodyVel) {
                    let zero = _mm_setzero_ps();
                    let u0 = _mm_unpacklo_ps(vx, vy);
                    let u1 = _mm_unpackhi_ps(vx, vy);
                    let u2 = _mm_unpacklo_ps(vz, zero);
                    let u3 = _mm_unpackhi_ps(vz, zero);
                    (
                        BodyVel { lin: m2v(_mm_movelh_ps(u0, u2)), spin: m2v(_mm_movelh_ps(u1, u3)) },
                        BodyVel { lin: m2v(_mm_movehl_ps(u2, u0)), spin: m2v(_mm_movehl_ps(u3, u1)) },
                    )
                }

                #[inline]
                #[target_feature(enable = $feature)]
                fn axis_lin_both(axis_v: __m128, inv_ab: __m128, sign_lo: __m128) -> (__m128, __m128, __m128, __m128) {
                    let j_xy = _mm_xor_ps(_mm_unpacklo_ps(axis_v, axis_v), sign_lo);
                    let r_xy = _mm_mul_ps(j_xy, inv_ab);
                    let jz = _mm_xor_ps(_mm_shuffle_ps::<0xAA>(axis_v, axis_v), sign_lo);
                    let rz = _mm_mul_ps(jz, inv_ab);
                    (j_xy, r_xy, jz, rz)
                }

                /// 3-axis transposed SIMD builder for rigid `MODE_BOTH_DYN` pairs: computes cross,
                /// `Mat3 * Vec3`, dot, reciprocal effective mass, and isotropic coupled tangent mass
                /// for `(normal, t1, t2)` simultaneously into pre-reserved output buffers.
                #[inline]
                #[target_feature(enable = $feature)]
                fn push_pair_points_both(
                    pb: &PairBuild,
                    bodies: &Bodies,
                    manifold: &Manifold,
                    warm_points: &[Impulse],
                    out: &mut ContactOut<'_>,
                ) {
                    assert!(
                        pb.flags & (SOFT | GENERAL) == 0,
                        "rigid SIMD builder requires zero softness and non-general flags"
                    );
                    let len = manifold.len as usize;
                    if len == 0 { return; }
                    let pos_i = bodies.pos[pb.i];
                    let pos_j = bodies.pos[pb.j];
                    let ia = bodies.inv_inertia[pb.i];
                    let ib = bodies.inv_inertia[pb.j];

                    let ax_x = _mm_set_ps(0.0, pb.t2.x, pb.t1.x, pb.normal.x);
                    let ax_y = _mm_set_ps(0.0, pb.t2.y, pb.t1.y, pb.normal.y);
                    let ax_z = _mm_set_ps(0.0, pb.t2.z, pb.t1.z, pb.normal.z);
                    let neg = _mm_set1_ps(-0.0);
                    let nx = _mm_xor_ps(ax_x, neg);
                    let ny = _mm_xor_ps(ax_y, neg);
                    let nz = _mm_xor_ps(ax_z, neg);
                    let la_v = _mm_set_ps(1.0, pb.t1_lin_a, pb.t0_lin_a, pb.n_lin_a);
                    let lb_v = _mm_set_ps(0.0, pb.t1_lin_b, pb.t0_lin_b, pb.n_lin_b);
                    let one = _mm_set1_ps(1.0);
                    let zero = _mm_setzero_ps();

                    let old_pts = out.points.len();
                    out.points.reserve(len);
                    out.pos_points.reserve(len);
                    let mut pos_count = 0usize;

                    for (point, p) in manifold.points[..len].iter().enumerate() {
                        let warm = warm_points[point];

                        let oa = p.pos - pos_i;
                        let oax = _mm_set1_ps(oa.x);
                        let oay = _mm_set1_ps(oa.y);
                        let oaz = _mm_set1_ps(oa.z);
                        let ja_x = _mm_sub_ps(_mm_mul_ps(oay, nz), _mm_mul_ps(oaz, ny));
                        let ja_y = _mm_sub_ps(_mm_mul_ps(oaz, nx), _mm_mul_ps(oax, nz));
                        let ja_z = _mm_sub_ps(_mm_mul_ps(oax, ny), _mm_mul_ps(oay, nx));
                        let ra_x = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(ia.x_axis.x), ja_x), _mm_mul_ps(_mm_set1_ps(ia.y_axis.x), ja_y)),
                            _mm_mul_ps(_mm_set1_ps(ia.z_axis.x), ja_z),
                        );
                        let ra_y = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(ia.x_axis.y), ja_x), _mm_mul_ps(_mm_set1_ps(ia.y_axis.y), ja_y)),
                            _mm_mul_ps(_mm_set1_ps(ia.z_axis.y), ja_z),
                        );
                        let ra_z = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(ia.x_axis.z), ja_x), _mm_mul_ps(_mm_set1_ps(ia.y_axis.z), ja_y)),
                            _mm_mul_ps(_mm_set1_ps(ia.z_axis.z), ja_z),
                        );
                        let dot_a = _mm_add_ps(_mm_add_ps(_mm_mul_ps(ja_x, ra_x), _mm_mul_ps(ja_y, ra_y)), _mm_mul_ps(ja_z, ra_z));

                        let ob = p.pos - pos_j;
                        let obx = _mm_set1_ps(ob.x);
                        let oby = _mm_set1_ps(ob.y);
                        let obz = _mm_set1_ps(ob.z);
                        let jb_x = _mm_sub_ps(_mm_mul_ps(oby, ax_z), _mm_mul_ps(obz, ax_y));
                        let jb_y = _mm_sub_ps(_mm_mul_ps(obz, ax_x), _mm_mul_ps(obx, ax_z));
                        let jb_z = _mm_sub_ps(_mm_mul_ps(obx, ax_y), _mm_mul_ps(oby, ax_x));
                        let rb_x = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(ib.x_axis.x), jb_x), _mm_mul_ps(_mm_set1_ps(ib.y_axis.x), jb_y)),
                            _mm_mul_ps(_mm_set1_ps(ib.z_axis.x), jb_z),
                        );
                        let rb_y = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(ib.x_axis.y), jb_x), _mm_mul_ps(_mm_set1_ps(ib.y_axis.y), jb_y)),
                            _mm_mul_ps(_mm_set1_ps(ib.z_axis.y), jb_z),
                        );
                        let rb_z = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(ib.x_axis.z), jb_x), _mm_mul_ps(_mm_set1_ps(ib.y_axis.z), jb_y)),
                            _mm_mul_ps(_mm_set1_ps(ib.z_axis.z), jb_z),
                        );
                        let dot_b = _mm_add_ps(_mm_add_ps(_mm_mul_ps(jb_x, rb_x), _mm_mul_ps(jb_y, rb_y)), _mm_mul_ps(jb_z, rb_z));

                        let denom = _mm_add_ps(_mm_add_ps(zero, _mm_add_ps(la_v, dot_a)), _mm_add_ps(lb_v, dot_b));
                        let mass = m2v(_mm_and_ps(_mm_div_ps(one, denom), _mm_cmpgt_ps(denom, zero)));

                        let n_ja = Vec3::new(_mm_cvtss_f32(ja_x), _mm_cvtss_f32(ja_y), _mm_cvtss_f32(ja_z));
                        let n_jb = Vec3::new(_mm_cvtss_f32(jb_x), _mm_cvtss_f32(jb_y), _mm_cvtss_f32(jb_z));
                        let closing = ((pb.lin_a_dot + n_ja.dot(pb.spin_a)) + pb.lin_b_dot) + n_jb.dot(pb.spin_b);
                        let n_target = if p.depth >= 0.0 {
                            contact_speed(closing, pb.normal_acceleration, pb.elasticity)
                        } else {
                            p.depth / pb.dt
                        };
                        let bias = (p.depth - SLOP).max(0.0) * pb.recovery / pb.dt;

                        let jx_01 = _mm_unpacklo_ps(ja_x, jb_x);
                        let jy_01 = _mm_unpacklo_ps(ja_y, jb_y);
                        let jz_01 = _mm_unpacklo_ps(ja_z, jb_z);
                        let rx_01 = _mm_unpacklo_ps(ra_x, rb_x);
                        let ry_01 = _mm_unpacklo_ps(ra_y, rb_y);
                        let rz_01 = _mm_unpacklo_ps(ra_z, rb_z);
                        let jx_2 = _mm_unpackhi_ps(ja_x, jb_x);
                        let jy_2 = _mm_unpackhi_ps(ja_y, jb_y);
                        let jz_2 = _mm_unpackhi_ps(ja_z, jb_z);
                        let rx_2 = _mm_unpackhi_ps(ra_x, rb_x);
                        let ry_2 = _mm_unpackhi_ps(ra_y, rb_y);
                        let rz_2 = _mm_unpackhi_ps(ra_z, rb_z);

                        let n_ang_j_xy = m2v(_mm_movelh_ps(jx_01, jy_01));
                        let n_ang_r_xy = m2v(_mm_movelh_ps(rx_01, ry_01));
                        let n_ang_zr = m2v(_mm_movelh_ps(jz_01, rz_01));

                        let t0_j_xy_m = _mm_movehl_ps(jy_01, jx_01);
                        let t0_zr_m = _mm_movehl_ps(rz_01, jz_01);
                        let t1_r_xy_m = _mm_movelh_ps(rx_2, ry_2);
                        let t1_zr_m = _mm_movelh_ps(jz_2, rz_2);

                        // Exact left-to-right `t0_ja.dot(t1_ra) + t0_jb.dot(t1_rb)` for isotropic tangent coupling.
                        let xy_p = _mm_mul_ps(t0_j_xy_m, t1_r_xy_m);
                        let xy_s = _mm_add_ps(xy_p, _mm_movehl_ps(xy_p, xy_p));
                        let z_p = _mm_mul_ps(t0_zr_m, _mm_movehl_ps(t1_zr_m, t1_zr_m));
                        let dot_ab = _mm_add_ps(xy_s, z_p);
                        let cross = _mm_cvtss_f32(_mm_add_ss(dot_ab, _mm_shuffle_ps::<0x55>(dot_ab, dot_ab)));
                        let t_mass = (mass.y.recip().max(mass.z.recip()) + cross.abs()).recip();

                        out.points.push(ContactPoint {
                            n_ang_j_xy,
                            n_ang_r_xy,
                            n_ang_zr,
                            n_target,
                            n_mass: mass.x,
                            n_impulse: warm.normal,
                            n_softness: 0.0,
                            t0_ang_j_xy: m2v(t0_j_xy_m),
                            t1_ang_j_xy: m2v(_mm_movelh_ps(jx_2, jy_2)),
                            t0_ang_zr: m2v(t0_zr_m),
                            t1_ang_zr: m2v(t1_zr_m),
                            t0_ang_r_xy: m2v(_mm_movehl_ps(ry_01, rx_01)),
                            t1_ang_r_xy: m2v(t1_r_xy_m),
                            t_mass,
                            t_softness: 0.0,
                            t_impulse: [warm.tangent.dot(pb.t1), warm.tangent.dot(pb.t2)],
                        });

                        if bias > 0.0 {
                            out.pos_points.push(PosPoint {
                                n_ang_j_xy,
                                n_ang_r_xy,
                                n_ang_zr,
                                bias,
                                n_mass: mass.x,
                                correction: 0.0,
                                _pad: 0.0,
                            });
                            pos_count += 1;
                        }
                    }

                    out.pairs.push(ContactPair {
                        normal_friction: Vec4::new(pb.normal.x, pb.normal.y, pb.normal.z, pb.friction),
                        t1_inva: Vec4::new(pb.t1.x, pb.t1.y, pb.t1.z, pb.inv_ma),
                        t2_invb: Vec4::new(pb.t2.x, pb.t2.y, pb.t2.z, pb.inv_mb),
                        a: pb.i as u32,
                        b: pb.j as u32,
                        point_start: old_pts as u32,
                        len: len as u8,
                        flags: MODE_BOTH_DYN,
                        _pad: [0; 2],
                    });
                    out.pair_save.push(PairSave { pair: pb.pair as u32, features: SavedFeatures::Consecutive(0) });
                    if pos_count > 0 {
                        out.pos_pairs.push(PosPair {
                            normal_inva: Vec4::new(pb.normal.x, pb.normal.y, pb.normal.z, pb.inv_ma),
                            inv_mb: pb.inv_mb,
                            a: pb.i as u32,
                            b: pb.j as u32,
                            len: pos_count as u8,
                            flags: MODE_BOTH_DYN,
                            _pad: [0; 2],
                        });
                    }
                }

                /// 3-axis transposed SIMD builder for rigid `MODE_B_ONLY` / `MODE_A_ONLY` pairs:
                /// skips the static body's cross/inertia math entirely and writes into pre-reserved
                /// output buffers.
                #[inline]
                #[target_feature(enable = $feature)]
                fn push_pair_points_one<const IS_B: bool>(
                    pb: &PairBuild,
                    bodies: &Bodies,
                    manifold: &Manifold,
                    warm_points: &[Impulse],
                    out: &mut ContactOut<'_>,
                ) {
                    assert!(
                        pb.flags & (SOFT | GENERAL) == 0,
                        "rigid SIMD builder requires zero softness and non-general flags"
                    );
                    let len = manifold.len as usize;
                    if len == 0 { return; }
                    let (body_pos, inv_i, lin_v, lin_dot, spin, flags) = if IS_B {
                        (
                            bodies.pos[pb.j],
                            bodies.inv_inertia[pb.j],
                            _mm_set_ps(1.0, pb.t1_lin_b, pb.t0_lin_b, pb.n_lin_b),
                            pb.lin_b_dot,
                            pb.spin_b,
                            MODE_B_ONLY,
                        )
                    } else {
                        (
                            bodies.pos[pb.i],
                            bodies.inv_inertia[pb.i],
                            _mm_set_ps(1.0, pb.t1_lin_a, pb.t0_lin_a, pb.n_lin_a),
                            pb.lin_a_dot,
                            pb.spin_a,
                            MODE_A_ONLY,
                        )
                    };

                    let mut ax_x = _mm_set_ps(0.0, pb.t2.x, pb.t1.x, pb.normal.x);
                    let mut ax_y = _mm_set_ps(0.0, pb.t2.y, pb.t1.y, pb.normal.y);
                    let mut ax_z = _mm_set_ps(0.0, pb.t2.z, pb.t1.z, pb.normal.z);
                    if !IS_B {
                        let neg = _mm_set1_ps(-0.0);
                        ax_x = _mm_xor_ps(ax_x, neg);
                        ax_y = _mm_xor_ps(ax_y, neg);
                        ax_z = _mm_xor_ps(ax_z, neg);
                    }
                    let one = _mm_set1_ps(1.0);
                    let zero = _mm_setzero_ps();

                    let old_pts = out.points.len();
                    out.points.reserve(len);
                    out.pos_points.reserve(len);
                    let mut pos_count = 0usize;

                    for (point, p) in manifold.points[..len].iter().enumerate() {
                        let warm = warm_points[point];

                        let o = p.pos - body_pos;
                        let ox = _mm_set1_ps(o.x);
                        let oy = _mm_set1_ps(o.y);
                        let oz = _mm_set1_ps(o.z);
                        let jx = _mm_sub_ps(_mm_mul_ps(oy, ax_z), _mm_mul_ps(oz, ax_y));
                        let jy = _mm_sub_ps(_mm_mul_ps(oz, ax_x), _mm_mul_ps(ox, ax_z));
                        let jz = _mm_sub_ps(_mm_mul_ps(ox, ax_y), _mm_mul_ps(oy, ax_x));
                        let rx = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(inv_i.x_axis.x), jx), _mm_mul_ps(_mm_set1_ps(inv_i.y_axis.x), jy)),
                            _mm_mul_ps(_mm_set1_ps(inv_i.z_axis.x), jz),
                        );
                        let ry = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(inv_i.x_axis.y), jx), _mm_mul_ps(_mm_set1_ps(inv_i.y_axis.y), jy)),
                            _mm_mul_ps(_mm_set1_ps(inv_i.z_axis.y), jz),
                        );
                        let rz = _mm_add_ps(
                            _mm_add_ps(_mm_mul_ps(_mm_set1_ps(inv_i.x_axis.z), jx), _mm_mul_ps(_mm_set1_ps(inv_i.y_axis.z), jy)),
                            _mm_mul_ps(_mm_set1_ps(inv_i.z_axis.z), jz),
                        );
                        let dot = _mm_add_ps(_mm_add_ps(_mm_mul_ps(jx, rx), _mm_mul_ps(jy, ry)), _mm_mul_ps(jz, rz));

                        let denom = _mm_add_ps(zero, _mm_add_ps(lin_v, dot));
                        let mass = m2v(_mm_and_ps(_mm_div_ps(one, denom), _mm_cmpgt_ps(denom, zero)));

                        let n_j = Vec3::new(_mm_cvtss_f32(jx), _mm_cvtss_f32(jy), _mm_cvtss_f32(jz));
                        let closing = lin_dot + n_j.dot(spin);
                        let n_target = if p.depth >= 0.0 {
                            contact_speed(closing, pb.normal_acceleration, pb.elasticity)
                        } else {
                            p.depth / pb.dt
                        };
                        let bias = (p.depth - SLOP).max(0.0) * pb.recovery / pb.dt;

                        let jt0 = _mm_unpacklo_ps(jx, jy);
                        let jt1 = _mm_unpackhi_ps(jx, jy);
                        let jt2 = _mm_unpacklo_ps(jz, zero);
                        let jt3 = _mm_unpackhi_ps(jz, zero);
                        let n_ang_j_xy = m2v(_mm_movelh_ps(jt0, jt2));
                        let t0_j_m = _mm_movehl_ps(jt2, jt0);
                        let t1_ang_j_xy = m2v(_mm_movelh_ps(jt1, jt3));

                        let rt0 = _mm_unpacklo_ps(rx, ry);
                        let rt1 = _mm_unpackhi_ps(rx, ry);
                        let rt2 = _mm_unpacklo_ps(rz, zero);
                        let rt3 = _mm_unpackhi_ps(rz, zero);
                        let n_ang_r_xy = m2v(_mm_movelh_ps(rt0, rt2));
                        let t0_ang_r_xy = m2v(_mm_movehl_ps(rt2, rt0));
                        let t1_r_m = _mm_movelh_ps(rt1, rt3);

                        // Static body's response is zero, so its dot term is ±0.0 and `.abs()`
                        // erases the sign bit identically to `t0_ja.dot(t1_ra) + t0_jb.dot(t1_rb)`.
                        let cross = dot3_exact(t0_j_m, t1_r_m);
                        let t_mass = (mass.y.recip().max(mass.z.recip()) + cross.abs()).recip();

                        out.points.push(ContactPoint {
                            n_ang_j_xy,
                            n_ang_r_xy,
                            n_ang_zr: Vec4::ZERO,
                            n_target,
                            n_mass: mass.x,
                            n_impulse: warm.normal,
                            n_softness: 0.0,
                            t0_ang_j_xy: m2v(t0_j_m),
                            t1_ang_j_xy,
                            t0_ang_zr: Vec4::ZERO,
                            t1_ang_zr: Vec4::ZERO,
                            t0_ang_r_xy,
                            t1_ang_r_xy: m2v(t1_r_m),
                            t_mass,
                            t_softness: 0.0,
                            t_impulse: [warm.tangent.dot(pb.t1), warm.tangent.dot(pb.t2)],
                        });

                        if bias > 0.0 {
                            out.pos_points.push(PosPoint {
                                n_ang_j_xy,
                                n_ang_r_xy,
                                n_ang_zr: Vec4::ZERO,
                                bias,
                                n_mass: mass.x,
                                correction: 0.0,
                                _pad: 0.0,
                            });
                            pos_count += 1;
                        }
                    }

                    out.pairs.push(ContactPair {
                        normal_friction: Vec4::new(pb.normal.x, pb.normal.y, pb.normal.z, pb.friction),
                        t1_inva: Vec4::new(pb.t1.x, pb.t1.y, pb.t1.z, pb.inv_ma),
                        t2_invb: Vec4::new(pb.t2.x, pb.t2.y, pb.t2.z, pb.inv_mb),
                        a: pb.i as u32,
                        b: pb.j as u32,
                        point_start: old_pts as u32,
                        len: len as u8,
                        flags,
                        _pad: [0; 2],
                    });
                    out.pair_save.push(PairSave { pair: pb.pair as u32, features: SavedFeatures::Consecutive(0) });
                    if pos_count > 0 {
                        out.pos_pairs.push(PosPair {
                            normal_inva: Vec4::new(pb.normal.x, pb.normal.y, pb.normal.z, pb.inv_ma),
                            inv_mb: pb.inv_mb,
                            a: pb.i as u32,
                            b: pb.j as u32,
                            len: pos_count as u8,
                            flags,
                            _pad: [0; 2],
                        });
                    }
                }

                #[target_feature(enable = $feature)]
                pub(in super::super) fn push_pair_points_fast(
                    pb: &PairBuild,
                    bodies: &Bodies,
                    manifold: &Manifold,
                    warm_points: &[Impulse],
                    out: &mut ContactOut<'_>,
                ) {
                    match pair_mode(pb.flags) {
                        PairMode::BothDyn => push_pair_points_both(pb, bodies, manifold, warm_points, out),
                        PairMode::BOnly => push_pair_points_one::<true>(pb, bodies, manifold, warm_points, out),
                        PairMode::AOnly => push_pair_points_one::<false>(pb, bodies, manifold, warm_points, out),
                        PairMode::General => unreachable!("push_pair_points_fast requires rigid fast-path mode"),
                    }
                }

                /// SIMD warm-start pass across all pairs using the same target feature and
                /// transposed/direct register layouts as the PGS sweeps.
                #[inline]
                #[target_feature(enable = $feature)]
                fn apply_warm_pairs(pairs: &[ContactPair], points: &[ContactPoint], vel: &mut [BodyVel]) {
                    let sign_lo = _mm_set_ps(0.0, -0.0, 0.0, -0.0);
                    let neg = _mm_set1_ps(-0.0);
                    let mask_xyz = _mm_castsi128_ps(_mm_set_epi32(0, -1, -1, -1));
                    let mut rest = points;
                    for pair in pairs {
                        let (pts, tail) = rest.split_at(pair.len as usize);
                        rest = tail;
                        let mode = pair_mode(pair.flags);
                        match mode {
                            PairMode::BothDyn => {
                                let mut any = false;
                                for pt in pts {
                                    if pt.n_impulse != 0.0 || pt.t_impulse[0] != 0.0 || pt.t_impulse[1] != 0.0 {
                                        any = true;
                                        break;
                                    }
                                }
                                if !any { continue; }
                                let a = pair.a as usize;
                                let b = pair.b as usize;
                                let (mut vx, mut vy, mut vz) = load_both(vel[a], vel[b]);
                                let n_f = v2m(pair.normal_friction);
                                let t1_a = v2m(pair.t1_inva);
                                let t2_b = v2m(pair.t2_invb);
                                let hi = _mm_unpackhi_ps(t1_a, t2_b);
                                let inv_ab = _mm_movehl_ps(hi, hi);
                                let (_, rn_xy, _, rn_z) = axis_lin_both(n_f, inv_ab, sign_lo);
                                let (_, rt0_xy, _, rt0_z) = axis_lin_both(t1_a, inv_ab, sign_lo);
                                let (_, rt1_xy, _, rt1_z) = axis_lin_both(t2_b, inv_ab, sign_lo);
                                for pt in pts {
                                    let dn = pt.n_impulse;
                                    if dn != 0.0 {
                                        let r_xy = v2m(pt.n_ang_r_xy);
                                        let zr = v2m(pt.n_ang_zr);
                                        let vd = _mm_set1_ps(dn);
                                        vx = _mm_add_ps(vx, _mm_mul_ps(_mm_movelh_ps(rn_xy, r_xy), vd));
                                        vy = _mm_add_ps(vy, _mm_mul_ps(_mm_movehl_ps(r_xy, rn_xy), vd));
                                        vz = _mm_add_ps(vz, _mm_mul_ps(_mm_shuffle_ps::<0xE4>(rn_z, zr), vd));
                                    }
                                    let d0 = pt.t_impulse[0];
                                    if d0 != 0.0 {
                                        let r_xy = v2m(pt.t0_ang_r_xy);
                                        let zr = v2m(pt.t0_ang_zr);
                                        let vd = _mm_set1_ps(d0);
                                        vx = _mm_add_ps(vx, _mm_mul_ps(_mm_movelh_ps(rt0_xy, r_xy), vd));
                                        vy = _mm_add_ps(vy, _mm_mul_ps(_mm_movehl_ps(r_xy, rt0_xy), vd));
                                        vz = _mm_add_ps(vz, _mm_mul_ps(_mm_shuffle_ps::<0xE4>(rt0_z, zr), vd));
                                    }
                                    let d1 = pt.t_impulse[1];
                                    if d1 != 0.0 {
                                        let r_xy = v2m(pt.t1_ang_r_xy);
                                        let zr = v2m(pt.t1_ang_zr);
                                        let vd = _mm_set1_ps(d1);
                                        vx = _mm_add_ps(vx, _mm_mul_ps(_mm_movelh_ps(rt1_xy, r_xy), vd));
                                        vy = _mm_add_ps(vy, _mm_mul_ps(_mm_movehl_ps(r_xy, rt1_xy), vd));
                                        vz = _mm_add_ps(vz, _mm_mul_ps(_mm_shuffle_ps::<0xE4>(rt1_z, zr), vd));
                                    }
                                }
                                let (va, vb) = store_both(vx, vy, vz);
                                vel[a] = va;
                                vel[b] = vb;
                            }
                            PairMode::BOnly | PairMode::AOnly => {
                                let mut any = false;
                                for pt in pts {
                                    if pt.n_impulse != 0.0 || pt.t_impulse[0] != 0.0 || pt.t_impulse[1] != 0.0 {
                                        any = true;
                                        break;
                                    }
                                }
                                if !any { continue; }
                                let is_b = mode == PairMode::BOnly;
                                let idx = if is_b { pair.b as usize } else { pair.a as usize };
                                let mut l = v2m(vel[idx].lin);
                                let mut s = v2m(vel[idx].spin);
                                let n_f = v2m(pair.normal_friction);
                                let t1_a = v2m(pair.t1_inva);
                                let t2_b = v2m(pair.t2_invb);
                                let (n, t1, t2, inv) = if is_b {
                                    (n_f, t1_a, t2_b, _mm_shuffle_ps::<0xFF>(t2_b, t2_b))
                                } else {
                                    (_mm_xor_ps(n_f, neg), _mm_xor_ps(t1_a, neg), _mm_xor_ps(t2_b, neg), _mm_shuffle_ps::<0xFF>(t1_a, t1_a))
                                };
                                let rn = _mm_and_ps(_mm_mul_ps(n, inv), mask_xyz);
                                let rt0 = _mm_and_ps(_mm_mul_ps(t1, inv), mask_xyz);
                                let rt1 = _mm_and_ps(_mm_mul_ps(t2, inv), mask_xyz);
                                for pt in pts {
                                    let dn = pt.n_impulse;
                                    if dn != 0.0 {
                                        let vd = _mm_set1_ps(dn);
                                        l = _mm_add_ps(l, _mm_mul_ps(rn, vd));
                                        s = _mm_add_ps(s, _mm_mul_ps(v2m(pt.n_ang_r_xy), vd));
                                    }
                                    let d0 = pt.t_impulse[0];
                                    if d0 != 0.0 {
                                        let vd = _mm_set1_ps(d0);
                                        l = _mm_add_ps(l, _mm_mul_ps(rt0, vd));
                                        s = _mm_add_ps(s, _mm_mul_ps(v2m(pt.t0_ang_r_xy), vd));
                                    }
                                    let d1 = pt.t_impulse[1];
                                    if d1 != 0.0 {
                                        let vd = _mm_set1_ps(d1);
                                        l = _mm_add_ps(l, _mm_mul_ps(rt1, vd));
                                        s = _mm_add_ps(s, _mm_mul_ps(v2m(pt.t1_ang_r_xy), vd));
                                    }
                                }
                                vel[idx] = BodyVel { lin: m2v(_mm_and_ps(l, mask_xyz)), spin: m2v(_mm_and_ps(s, mask_xyz)) };
                            }
                            PairMode::General => super::super::apply_warm_pair(pair, pts, vel),
                        }
                    }
                }

                // Macro-inlined pair velocity body so `solve_vel_ungated_contacts` executes with
                // zero per-pair calls (Rust forbids `#[inline(always)]` on `#[target_feature]`,
                // causing LLVM to emit out-of-line Win64 calls saving `xmm6..xmm15` otherwise).
                macro_rules! solve_vel_pair_inline {
                    ($pair:expr, $pts:expr, $vel:expr) => {{
                        let pair: &ContactPair = $pair;
                        let points: &mut [ContactPoint] = $pts;
                        let vel: &mut [BodyVel] = $vel;
                        let mode = pair_mode(pair.flags);
                        match mode {
                            PairMode::BothDyn => {
                                let a = pair.a as usize;
                                let b = pair.b as usize;
                                let (mut vx, mut vy, mut vz) = load_both(vel[a], vel[b]);

                                let n_f = v2m(pair.normal_friction);
                                let t1_a = v2m(pair.t1_inva);
                                let t2_b = v2m(pair.t2_invb);
                                let hi = _mm_unpackhi_ps(t1_a, t2_b);
                                let inv_ab = _mm_movehl_ps(hi, hi);
                                let sign_lo = _mm_set_ps(0.0, -0.0, 0.0, -0.0);

                                // Separate `(j_z, r_z)` combined via `_mm_shuffle_ps::<0xE4>(r_z, zr)` keeps
                                // every spilled stack reload at offset `+0` (full 16-byte STLF hit on Zen,
                                // avoiding 8-byte `+8` `vmovlps` store-to-load forwarding replays).
                                let (jn_xy, rn_xy, jn_z, rn_z) = axis_lin_both(n_f, inv_ab, sign_lo);
                                let (jt0_xy, rt0_xy, jt0_z, rt0_z) = axis_lin_both(t1_a, inv_ab, sign_lo);
                                let (jt1_xy, rt1_xy, jt1_z, rt1_z) = axis_lin_both(t2_b, inv_ab, sign_lo);

                                let mut dirty = false;
                                let mut changed_bits = 0u32;

                                for pt in points {
                                    let n_j_xy = v2m(pt.n_ang_j_xy);
                                    let n_zr = v2m(pt.n_ang_zr);
                                    let jx = _mm_movelh_ps(jn_xy, n_j_xy);
                                    let jy = _mm_movehl_ps(n_j_xy, jn_xy);
                                    let jz = _mm_movelh_ps(jn_z, n_zr);
                                    let speed_n = reduce_both(_mm_add_ps(_mm_add_ps(_mm_mul_ps(jx, vx), _mm_mul_ps(jy, vy)), _mm_mul_ps(jz, vz)));

                                    let old_n = pt.n_impulse;
                                    let next_n = (old_n + (pt.n_target - speed_n) * pt.n_mass).max(0.0);
                                    let dn = next_n - old_n;
                                    pt.n_impulse = next_n;
                                    changed_bits |= next_n.to_bits() ^ old_n.to_bits();
                                    if dn != 0.0 {
                                        dirty = true;
                                        let n_r_xy = v2m(pt.n_ang_r_xy);
                                        let rx = _mm_movelh_ps(rn_xy, n_r_xy);
                                        let ry = _mm_movehl_ps(n_r_xy, rn_xy);
                                        let rz = _mm_shuffle_ps::<0xE4>(rn_z, n_zr);
                                        let vd = _mm_set1_ps(dn);
                                        vx = _mm_add_ps(vx, _mm_mul_ps(rx, vd));
                                        vy = _mm_add_ps(vy, _mm_mul_ps(ry, vd));
                                        vz = _mm_add_ps(vz, _mm_mul_ps(rz, vd));
                                    }

                                    let t0_j_xy = v2m(pt.t0_ang_j_xy);
                                    let t0_zr = v2m(pt.t0_ang_zr);
                                    let j0x = _mm_movelh_ps(jt0_xy, t0_j_xy);
                                    let j0y = _mm_movehl_ps(t0_j_xy, jt0_xy);
                                    let j0z = _mm_movelh_ps(jt0_z, t0_zr);
                                    let s0 = reduce_both(_mm_add_ps(_mm_add_ps(_mm_mul_ps(j0x, vx), _mm_mul_ps(j0y, vy)), _mm_mul_ps(j0z, vz)));

                                    let t1_j_xy = v2m(pt.t1_ang_j_xy);
                                    let t1_zr = v2m(pt.t1_ang_zr);
                                    let j1x = _mm_movelh_ps(jt1_xy, t1_j_xy);
                                    let j1y = _mm_movehl_ps(t1_j_xy, jt1_xy);
                                    let j1z = _mm_movelh_ps(jt1_z, t1_zr);
                                    let s1 = reduce_both(_mm_add_ps(_mm_add_ps(_mm_mul_ps(j1x, vx), _mm_mul_ps(j1y, vy)), _mm_mul_ps(j1z, vz)));

                                    let old0 = pt.t_impulse[0];
                                    let old1 = pt.t_impulse[1];
                                    let tm = pt.t_mass;
                                    let x = old0 + (0.0 - s0) * tm;
                                    let y = old1 + (0.0 - s1) * tm;
                                    let limit = pair.normal_friction.w * next_n;
                                    let len2 = x * x + y * y;
                                    // Keep scalar `scale` branch (not tuple `(x*s, y*s)`): prevents LLVM's
                                    // SLP/SimplifyCFG from speculating `vsqrtss + vdivss` on sticking points.
                                    let scale = if len2 > limit * limit { limit / len2.sqrt() } else { 1.0 };
                                    let next0 = x * scale;
                                    let next1 = y * scale;
                                    pt.t_impulse = [next0, next1];
                                    changed_bits |= (next0.to_bits() ^ old0.to_bits()) | (next1.to_bits() ^ old1.to_bits());

                                    let d0 = next0 - old0;
                                    if d0 != 0.0 {
                                        dirty = true;
                                        let t0_r_xy = v2m(pt.t0_ang_r_xy);
                                        let rx = _mm_movelh_ps(rt0_xy, t0_r_xy);
                                        let ry = _mm_movehl_ps(t0_r_xy, rt0_xy);
                                        let rz = _mm_shuffle_ps::<0xE4>(rt0_z, t0_zr);
                                        let vd = _mm_set1_ps(d0);
                                        vx = _mm_add_ps(vx, _mm_mul_ps(rx, vd));
                                        vy = _mm_add_ps(vy, _mm_mul_ps(ry, vd));
                                        vz = _mm_add_ps(vz, _mm_mul_ps(rz, vd));
                                    }
                                    let d1 = next1 - old1;
                                    if d1 != 0.0 {
                                        dirty = true;
                                        let t1_r_xy = v2m(pt.t1_ang_r_xy);
                                        let rx = _mm_movelh_ps(rt1_xy, t1_r_xy);
                                        let ry = _mm_movehl_ps(t1_r_xy, rt1_xy);
                                        let rz = _mm_shuffle_ps::<0xE4>(rt1_z, t1_zr);
                                        let vd = _mm_set1_ps(d1);
                                        vx = _mm_add_ps(vx, _mm_mul_ps(rx, vd));
                                        vy = _mm_add_ps(vy, _mm_mul_ps(ry, vd));
                                        vz = _mm_add_ps(vz, _mm_mul_ps(rz, vd));
                                    }
                                }

                                if dirty {
                                    let (va, vb) = store_both(vx, vy, vz);
                                    vel[a] = va;
                                    vel[b] = vb;
                                }
                                (changed_bits != 0 || dirty, dirty)
                            }
                            PairMode::BOnly | PairMode::AOnly => {
                                let is_b = mode == PairMode::BOnly;
                                let idx = if is_b { pair.b as usize } else { pair.a as usize };
                                let body = vel[idx];
                                let mut l = v2m(body.lin);
                                let mut s = v2m(body.spin);

                                let n_f = v2m(pair.normal_friction);
                                let t1_a = v2m(pair.t1_inva);
                                let t2_b = v2m(pair.t2_invb);
                                let friction = pair.normal_friction.w;
                                let inv = if is_b {
                                    _mm_shuffle_ps::<0xFF>(t2_b, t2_b)
                                } else {
                                    _mm_shuffle_ps::<0xFF>(t1_a, t1_a)
                                };
                                let (n, t1, t2) = if is_b {
                                    (n_f, t1_a, t2_b)
                                } else {
                                    let neg = _mm_set1_ps(-0.0);
                                    (_mm_xor_ps(n_f, neg), _mm_xor_ps(t1_a, neg), _mm_xor_ps(t2_b, neg))
                                };
                                let mask_xyz = _mm_castsi128_ps(_mm_set_epi32(0, -1, -1, -1));
                                let rn = _mm_and_ps(_mm_mul_ps(n, inv), mask_xyz);
                                let rt0 = _mm_and_ps(_mm_mul_ps(t1, inv), mask_xyz);
                                let rt1 = _mm_and_ps(_mm_mul_ps(t2, inv), mask_xyz);

                                let mut dirty = false;
                                let mut changed_bits = 0u32;

                                for pt in points {
                                    let speed_n = dot3_exact(n, l) + dot3_exact(v2m(pt.n_ang_j_xy), s);
                                    let old_n = pt.n_impulse;
                                    let next_n = (old_n + (pt.n_target - speed_n) * pt.n_mass).max(0.0);
                                    let dn = next_n - old_n;
                                    pt.n_impulse = next_n;
                                    changed_bits |= next_n.to_bits() ^ old_n.to_bits();
                                    if dn != 0.0 {
                                        dirty = true;
                                        let vd = _mm_set1_ps(dn);
                                        l = _mm_add_ps(l, _mm_mul_ps(rn, vd));
                                        s = _mm_add_ps(s, _mm_mul_ps(v2m(pt.n_ang_r_xy), vd));
                                    }

                                    let s0 = dot3_exact(t1, l) + dot3_exact(v2m(pt.t0_ang_j_xy), s);
                                    let s1 = dot3_exact(t2, l) + dot3_exact(v2m(pt.t1_ang_j_xy), s);
                                    let old0 = pt.t_impulse[0];
                                    let old1 = pt.t_impulse[1];
                                    let tm = pt.t_mass;
                                    let x = old0 + (0.0 - s0) * tm;
                                    let y = old1 + (0.0 - s1) * tm;
                                    let limit = friction * next_n;
                                    let len2 = x * x + y * y;
                                    let scale = if len2 > limit * limit { limit / len2.sqrt() } else { 1.0 };
                                    let next0 = x * scale;
                                    let next1 = y * scale;
                                    pt.t_impulse = [next0, next1];
                                    changed_bits |= (next0.to_bits() ^ old0.to_bits()) | (next1.to_bits() ^ old1.to_bits());

                                    let d0 = next0 - old0;
                                    if d0 != 0.0 {
                                        dirty = true;
                                        let vd = _mm_set1_ps(d0);
                                        l = _mm_add_ps(l, _mm_mul_ps(rt0, vd));
                                        s = _mm_add_ps(s, _mm_mul_ps(v2m(pt.t0_ang_r_xy), vd));
                                    }
                                    let d1 = next1 - old1;
                                    if d1 != 0.0 {
                                        dirty = true;
                                        let vd = _mm_set1_ps(d1);
                                        l = _mm_add_ps(l, _mm_mul_ps(rt1, vd));
                                        s = _mm_add_ps(s, _mm_mul_ps(v2m(pt.t1_ang_r_xy), vd));
                                    }
                                }

                                if dirty {
                                    vel[idx] = BodyVel { lin: m2v(_mm_and_ps(l, mask_xyz)), spin: m2v(_mm_and_ps(s, mask_xyz)) };
                                }
                                (changed_bits != 0 || dirty, dirty)
                            }
                            PairMode::General => solve_pair_general(pair, points, vel),
                        }
                    }};
                }

                #[inline]
                #[target_feature(enable = $feature)]
                fn dispatch_pair(pair: &ContactPair, pts: &mut [ContactPoint], vel: &mut [BodyVel]) -> (bool, bool) {
                    solve_vel_pair_inline!(pair, pts, vel)
                }

                /// Dedicated contact-only ungated PGS sweep with macro-inlined pair kernels
                /// (zero per-pair calls, zero external-row register pressure, zero STLF stalls).
                #[inline(never)]
                #[target_feature(enable = $feature)]
                fn solve_vel_ungated_contacts(
                    pairs: &[ContactPair],
                    points: &mut [ContactPoint],
                    vel: &mut [BodyVel],
                    sweeps: usize,
                ) {
                    for _ in 0..sweeps {
                        let mut changed = false;
                        let mut rest = &mut *points;
                        for pair in pairs {
                            let (pts, tail) = rest.split_at_mut(pair.len as usize);
                            rest = tail;
                            changed |= solve_vel_pair_inline!(pair, pts, vel).0;
                        }
                        if !changed { break; }
                    }
                }

                #[inline(never)]
                #[target_feature(enable = $feature)]
                fn solve_vel_ungated(
                    external: &mut [(usize, ExternalEquation)],
                    blocks: &[ImpulseBlock],
                    pairs: &[ContactPair],
                    points: &mut [ContactPoint],
                    vel: &mut [BodyVel],
                    sweeps: usize,
                ) {
                    if external.is_empty() {
                        solve_vel_ungated_contacts(pairs, points, vel, sweeps);
                        return;
                    }
                    for s in 0..sweeps {
                        let mut changed = sweep_external_packed::<false>(external, blocks, vel, s + 1 == sweeps, None);
                        let mut rest = &mut *points;
                        for pair in pairs {
                            let (pts, tail) = rest.split_at_mut(pair.len as usize);
                            rest = tail;
                            changed |= dispatch_pair(pair, pts, vel).0;
                        }
                        if !changed { break; }
                    }
                }

                #[inline(never)]
                #[target_feature(enable = $feature)]
                fn solve_vel_gated(
                    external: &mut [(usize, ExternalEquation)],
                    blocks: &[ImpulseBlock],
                    pairs: &[ContactPair],
                    points: &mut [ContactPoint],
                    vel: &mut [BodyVel],
                    gate_state: &mut GateState<'_>,
                ) -> bool {
                    let mut changed = sweep_external_packed::<false>(external, blocks, vel, false, Some((gate_state.body_ver, gate_state.ver)));
                    let mut clean_pairs = 0usize;
                    gate_state.gates.clear();
                    gate_state.gates.reserve(pairs.len());
                    let mut rest = &mut *points;
                    for pair in pairs {
                        let (pts, tail) = rest.split_at_mut(pair.len as usize);
                        rest = tail;
                        let (c, wrote) = dispatch_pair(pair, pts, vel);
                        let a = pair.a;
                        let b = pair.b;
                        if wrote {
                            *gate_state.ver += 1;
                            if pair.flags & DYN_A != 0 { gate_state.body_ver[a as usize] = *gate_state.ver; }
                            if pair.flags & DYN_B != 0 { gate_state.body_ver[b as usize] = *gate_state.ver; }
                        }
                        changed |= c;
                        let (va, vb) = if !c && !wrote {
                            clean_pairs += 1;
                            (gate_state.body_ver[a as usize], gate_state.body_ver[b as usize])
                        } else {
                            (UNVERIFIED, UNVERIFIED)
                        };
                        gate_state.gates.push(PairGate { a, b, va, vb });
                    }
                    if !changed { return true; }

                    if clean_pairs * 16 < pairs.len() {
                        solve_vel_ungated(external, blocks, pairs, points, vel, SWEEPS - 1);
                        return false;
                    }

                    for sweep in 1..SWEEPS {
                        let mut sweep_changed = sweep_external_packed::<false>(
                            external,
                            blocks,
                            vel,
                            sweep + 1 == SWEEPS,
                            Some((gate_state.body_ver, gate_state.ver)),
                        );
                        let mut skipped = 0usize;
                        let mut rest = &mut *points;
                        for (pair, gate) in pairs.iter().zip(gate_state.gates.iter_mut()) {
                            let (pts, tail) = rest.split_at_mut(pair.len as usize);
                            rest = tail;
                            let a = gate.a as usize;
                            let b = gate.b as usize;
                            if gate.va == gate_state.body_ver[a] && gate.vb == gate_state.body_ver[b] {
                                skipped += 1;
                                continue;
                            }
                            let (c, wrote) = dispatch_pair(pair, pts, vel);
                            if wrote {
                                *gate_state.ver += 1;
                                if pair.flags & DYN_A != 0 { gate_state.body_ver[a] = *gate_state.ver; }
                                if pair.flags & DYN_B != 0 { gate_state.body_ver[b] = *gate_state.ver; }
                            }
                            sweep_changed |= c;
                            if !c && !wrote {
                                gate.va = gate_state.body_ver[a];
                                gate.vb = gate_state.body_ver[b];
                            } else {
                                gate.va = UNVERIFIED;
                            }
                        }
                        if !sweep_changed { break; }
                        if sweep == 1 && skipped * 32 < pairs.len() {
                            solve_vel_ungated(external, blocks, pairs, points, vel, SWEEPS - 2);
                            return false;
                        }
                    }
                    true
                }

                #[target_feature(enable = $feature)]
                pub fn solve_vel(
                    external: &mut [(usize, ExternalEquation)],
                    blocks: &[ImpulseBlock],
                    pairs: &[ContactPair],
                    points: &mut [ContactPoint],
                    vel: &mut [BodyVel],
                    gate_state: Option<&mut GateState<'_>>,
                ) -> bool {
                    apply_warm_pairs(pairs, points, vel);
                    if let Some(gs) = gate_state {
                        solve_vel_gated(external, blocks, pairs, points, vel, gs)
                    } else {
                        solve_vel_ungated(external, blocks, pairs, points, vel, SWEEPS);
                        false
                    }
                }

                macro_rules! solve_pos_pair_inline {
                    ($pair:expr, $pts:expr, $corr:expr) => {{
                        let pair: &PosPair = $pair;
                        let points: &mut [PosPoint] = $pts;
                        let corr: &mut [BodyVel] = $corr;
                        let mode = pair_mode(pair.flags);
                        match mode {
                            PairMode::BothDyn => {
                                let a = pair.a as usize;
                                let b = pair.b as usize;
                                let (mut vx, mut vy, mut vz) = load_both(corr[a], corr[b]);
                                let n_a = v2m(pair.normal_inva);
                                let inv_a = _mm_shuffle_ps::<0xFF>(n_a, n_a);
                                let inv_b = _mm_set1_ps(pair.inv_mb);
                                let inv_ab = _mm_unpacklo_ps(inv_a, inv_b);
                                let sign_lo = _mm_set_ps(0.0, -0.0, 0.0, -0.0);
                                let (jn_xy, rn_xy, jn_z, rn_z) = axis_lin_both(n_a, inv_ab, sign_lo);
                                let mut dirty = false;
                                let mut active = false;
                                for pt in points {
                                    let n_j_xy = v2m(pt.n_ang_j_xy);
                                    let n_zr = v2m(pt.n_ang_zr);
                                    let jx = _mm_movelh_ps(jn_xy, n_j_xy);
                                    let jy = _mm_movehl_ps(n_j_xy, jn_xy);
                                    let jz = _mm_movelh_ps(jn_z, n_zr);
                                    let speed = reduce_both(_mm_add_ps(_mm_add_ps(_mm_mul_ps(jx, vx), _mm_mul_ps(jy, vy)), _mm_mul_ps(jz, vz)));
                                    let old = pt.correction;
                                    let next = (old + (pt.bias - speed) * pt.n_mass).max(0.0);
                                    let delta = next - old;
                                    if delta != 0.0 || next.to_bits() != old.to_bits() {
                                        active = true;
                                        pt.correction = next;
                                        if delta != 0.0 {
                                            dirty = true;
                                            let n_r_xy = v2m(pt.n_ang_r_xy);
                                            let rx = _mm_movelh_ps(rn_xy, n_r_xy);
                                            let ry = _mm_movehl_ps(n_r_xy, rn_xy);
                                            let rz = _mm_shuffle_ps::<0xE4>(rn_z, n_zr);
                                            let vd = _mm_set1_ps(delta);
                                            vx = _mm_add_ps(vx, _mm_mul_ps(rx, vd));
                                            vy = _mm_add_ps(vy, _mm_mul_ps(ry, vd));
                                            vz = _mm_add_ps(vz, _mm_mul_ps(rz, vd));
                                        }
                                    }
                                }
                                if dirty {
                                    let (va, vb) = store_both(vx, vy, vz);
                                    corr[a] = va;
                                    corr[b] = vb;
                                }
                                (active, dirty)
                            }
                            PairMode::BOnly | PairMode::AOnly => {
                                let is_b = mode == PairMode::BOnly;
                                let idx = if is_b { pair.b as usize } else { pair.a as usize };
                                let body = corr[idx];
                                let mut l = v2m(body.lin);
                                let mut s = v2m(body.spin);
                                let n_a = v2m(pair.normal_inva);
                                let n = if is_b { n_a } else { _mm_xor_ps(n_a, _mm_set1_ps(-0.0)) };
                                let inv = if is_b {
                                    _mm_set1_ps(pair.inv_mb)
                                } else {
                                    _mm_shuffle_ps::<0xFF>(n_a, n_a)
                                };
                                let mask_xyz = _mm_castsi128_ps(_mm_set_epi32(0, -1, -1, -1));
                                let rn = _mm_and_ps(_mm_mul_ps(n, inv), mask_xyz);
                                let mut dirty = false;
                                let mut active = false;
                                for pt in points {
                                    let speed = dot3_exact(n, l) + dot3_exact(v2m(pt.n_ang_j_xy), s);
                                    let old = pt.correction;
                                    let next = (old + (pt.bias - speed) * pt.n_mass).max(0.0);
                                    let delta = next - old;
                                    if delta != 0.0 || next.to_bits() != old.to_bits() {
                                        active = true;
                                        pt.correction = next;
                                        if delta != 0.0 {
                                            dirty = true;
                                            let vd = _mm_set1_ps(delta);
                                            l = _mm_add_ps(l, _mm_mul_ps(rn, vd));
                                            s = _mm_add_ps(s, _mm_mul_ps(v2m(pt.n_ang_r_xy), vd));
                                        }
                                    }
                                }
                                if dirty {
                                    corr[idx] = BodyVel { lin: m2v(_mm_and_ps(l, mask_xyz)), spin: m2v(_mm_and_ps(s, mask_xyz)) };
                                }
                                (active, dirty)
                            }
                            PairMode::General => solve_pos_pair_general(pair, points, corr),
                        }
                    }};
                }

                #[inline]
                #[target_feature(enable = $feature)]
                fn solve_pos_pair(
                    pair: &PosPair,
                    points: &mut [PosPoint],
                    corr: &mut [BodyVel],
                ) -> (bool, bool) {
                    solve_pos_pair_inline!(pair, points, corr)
                }

                #[inline(never)]
                #[target_feature(enable = $feature)]
                fn solve_pos_ungated(
                    external: &mut [(usize, ExternalEquation)],
                    pos_pairs: &[PosPair],
                    pos_points: &mut [PosPoint],
                    corr: &mut [BodyVel],
                    sweeps: usize,
                ) {
                    if external.is_empty() {
                        for _ in 0..sweeps {
                            let mut changed = false;
                            let mut rest = &mut *pos_points;
                            for pair in pos_pairs {
                                let (pts, tail) = rest.split_at_mut(pair.len as usize);
                                rest = tail;
                                changed |= solve_pos_pair_inline!(pair, pts, corr).0;
                            }
                            if !changed { break; }
                        }
                        return;
                    }
                    for s in 0..sweeps {
                        let mut changed = sweep_external_packed::<true>(external, &[], corr, s + 1 == sweeps, None);
                        let mut rest = &mut *pos_points;
                        for pair in pos_pairs {
                            let (pts, tail) = rest.split_at_mut(pair.len as usize);
                            rest = tail;
                            changed |= solve_pos_pair_inline!(pair, pts, corr).0;
                        }
                        if !changed { break; }
                    }
                }

                #[inline(never)]
                #[target_feature(enable = $feature)]
                fn solve_pos_gated(
                    external: &mut [(usize, ExternalEquation)],
                    pos_pairs: &[PosPair],
                    pos_points: &mut [PosPoint],
                    corr: &mut [BodyVel],
                    gate_state: &mut GateState<'_>,
                ) -> bool {
                    gate_state.gates.clear();
                    gate_state.gates.reserve(pos_pairs.len());
                    let mut changed = sweep_external_packed::<true>(external, &[], corr, false, Some((gate_state.body_ver, gate_state.ver)));
                    let mut clean_pairs = 0usize;
                    let mut rest = &mut *pos_points;
                    for pair in pos_pairs {
                        let (pts, tail) = rest.split_at_mut(pair.len as usize);
                        rest = tail;
                        let (active, wrote) = solve_pos_pair(pair, pts, corr);
                        let a = pair.a;
                        let b = pair.b;
                        if wrote {
                            *gate_state.ver += 1;
                            if pair.flags & DYN_A != 0 { gate_state.body_ver[a as usize] = *gate_state.ver; }
                            if pair.flags & DYN_B != 0 { gate_state.body_ver[b as usize] = *gate_state.ver; }
                        }
                        changed |= active;
                        let (va, vb) = if !active {
                            clean_pairs += 1;
                            (gate_state.body_ver[a as usize], gate_state.body_ver[b as usize])
                        } else {
                            (UNVERIFIED, UNVERIFIED)
                        };
                        gate_state.gates.push(PairGate { a, b, va, vb });
                    }
                    if !changed { return true; }

                    if clean_pairs * 16 < pos_pairs.len() {
                        solve_pos_ungated(external, pos_pairs, pos_points, corr, POSITION_SWEEPS - 1);
                        return false;
                    }

                    for sweep in 1..POSITION_SWEEPS {
                        let mut sweep_changed = sweep_external_packed::<true>(
                            external,
                            &[],
                            corr,
                            sweep + 1 == POSITION_SWEEPS,
                            Some((gate_state.body_ver, gate_state.ver)),
                        );
                        let mut skipped = 0usize;
                        let mut rest = &mut *pos_points;
                        for (pair, gate) in pos_pairs.iter().zip(gate_state.gates.iter_mut()) {
                            let (pts, tail) = rest.split_at_mut(pair.len as usize);
                            rest = tail;
                            let a = gate.a as usize;
                            let b = gate.b as usize;
                            if gate.va == gate_state.body_ver[a] && gate.vb == gate_state.body_ver[b] {
                                skipped += 1;
                                continue;
                            }
                            let (active, wrote) = solve_pos_pair(pair, pts, corr);
                            if active {
                                sweep_changed = true;
                                if wrote {
                                    *gate_state.ver += 1;
                                    if pair.flags & DYN_A != 0 { gate_state.body_ver[a] = *gate_state.ver; }
                                    if pair.flags & DYN_B != 0 { gate_state.body_ver[b] = *gate_state.ver; }
                                }
                                gate.va = UNVERIFIED;
                            } else {
                                gate.va = gate_state.body_ver[a];
                                gate.vb = gate_state.body_ver[b];
                            }
                        }
                        if !sweep_changed { break; }
                        if sweep == 1 && skipped * 32 < pos_pairs.len() {
                            solve_pos_ungated(external, pos_pairs, pos_points, corr, POSITION_SWEEPS - 2);
                            return false;
                        }
                    }
                    true
                }

                #[target_feature(enable = $feature)]
                pub fn solve_pos(
                    external: &mut [(usize, ExternalEquation)],
                    pos_pairs: &[PosPair],
                    pos_points: &mut [PosPoint],
                    corr: &mut [BodyVel],
                    gate_state: Option<&mut GateState<'_>>,
                ) -> bool {
                    if let Some(gs) = gate_state {
                        solve_pos_gated(external, pos_pairs, pos_points, corr, gs)
                    } else {
                        solve_pos_ungated(external, pos_pairs, pos_points, corr, POSITION_SWEEPS);
                        false
                    }
                }
            }
        };
    }

    impl_simd_kernels!(sse2, "sse2");
    impl_simd_kernels!(avx2, "avx2");
}

#[doc(hidden)]
pub fn solve_vel_scalar(
    external: &mut [(usize, ExternalEquation)],
    blocks: &[ImpulseBlock],
    pairs: &[ContactPair],
    points: &mut [ContactPoint],
    vel: &mut [BodyVel],
    gate_state: Option<&mut GateState<'_>>,
) -> bool {
    let mut rest = &*points;
    for pair in pairs {
        let (pts, tail) = rest.split_at(pair.len as usize);
        rest = tail;
        apply_warm_pair(pair, pts, vel);
    }
    let Some(gs) = gate_state else {
        for sweep in 0..SWEEPS {
            let mut changed = sweep_external_packed::<false>(external, blocks, vel, sweep + 1 == SWEEPS, None);
            let mut rest = &mut *points;
            for pair in pairs {
                let (pts, tail) = rest.split_at_mut(pair.len as usize);
                rest = tail;
                changed |= solve_pair_general(pair, pts, vel).0;
            }
            if !changed { break; }
        }
        return false;
    };

    let mut changed = sweep_external_packed::<false>(external, blocks, vel, false, Some((gs.body_ver, gs.ver)));
    let mut clean_pairs = 0usize;
    gs.gates.clear();
    gs.gates.reserve(pairs.len());
    let mut rest = &mut *points;
    for pair in pairs {
        let (pts, tail) = rest.split_at_mut(pair.len as usize);
        rest = tail;
        let (c, wrote) = solve_pair_general(pair, pts, vel);
        let a = pair.a;
        let b = pair.b;
        if wrote {
            *gs.ver += 1;
            if pair.flags & DYN_A != 0 { gs.body_ver[a as usize] = *gs.ver; }
            if pair.flags & DYN_B != 0 { gs.body_ver[b as usize] = *gs.ver; }
        }
        changed |= c;
        let (va, vb) = if !c && !wrote {
            clean_pairs += 1;
            (gs.body_ver[a as usize], gs.body_ver[b as usize])
        } else {
            (UNVERIFIED, UNVERIFIED)
        };
        gs.gates.push(PairGate { a, b, va, vb });
    }
    if !changed { return true; }
    if clean_pairs * 16 < pairs.len() {
        for sweep in 1..SWEEPS {
            let mut sweep_changed = sweep_external_packed::<false>(external, blocks, vel, sweep + 1 == SWEEPS, None);
            let mut rest = &mut *points;
            for pair in pairs {
                let (pts, tail) = rest.split_at_mut(pair.len as usize);
                rest = tail;
                sweep_changed |= solve_pair_general(pair, pts, vel).0;
            }
            if !sweep_changed { break; }
        }
        return false;
    }
    for sweep in 1..SWEEPS {
        let mut sweep_changed = sweep_external_packed::<false>(external, blocks, vel, sweep + 1 == SWEEPS, Some((gs.body_ver, gs.ver)));
        let mut skipped = 0usize;
        let mut rest = &mut *points;
        for (pair, gate) in pairs.iter().zip(gs.gates.iter_mut()) {
            let (pts, tail) = rest.split_at_mut(pair.len as usize);
            rest = tail;
            let a = gate.a as usize;
            let b = gate.b as usize;
            if gate.va == gs.body_ver[a] && gate.vb == gs.body_ver[b] {
                skipped += 1;
                continue;
            }
            let (c, wrote) = solve_pair_general(pair, pts, vel);
            if wrote {
                *gs.ver += 1;
                if pair.flags & DYN_A != 0 { gs.body_ver[a] = *gs.ver; }
                if pair.flags & DYN_B != 0 { gs.body_ver[b] = *gs.ver; }
            }
            sweep_changed |= c;
            if !c && !wrote {
                gate.va = gs.body_ver[a];
                gate.vb = gs.body_ver[b];
            } else {
                gate.va = UNVERIFIED;
            }
        }
        if !sweep_changed { break; }
        if sweep == 1 && skipped * 32 < pairs.len() {
            for s in 2..SWEEPS {
                let mut sc = sweep_external_packed::<false>(external, blocks, vel, s + 1 == SWEEPS, None);
                let mut rest = &mut *points;
                for pair in pairs {
                    let (pts, tail) = rest.split_at_mut(pair.len as usize);
                    rest = tail;
                    sc |= solve_pair_general(pair, pts, vel).0;
                }
                if !sc { break; }
            }
            return false;
        }
    }
    true
}

#[doc(hidden)]
pub fn solve_pos_scalar(
    external: &mut [(usize, ExternalEquation)],
    pos_pairs: &[PosPair],
    pos_points: &mut [PosPoint],
    corr: &mut [BodyVel],
    gate_state: Option<&mut GateState<'_>>,
) -> bool {
    let Some(gs) = gate_state else {
        for sweep in 0..POSITION_SWEEPS {
            let mut changed = sweep_external_packed::<true>(external, &[], corr, sweep + 1 == POSITION_SWEEPS, None);
            let mut rest = &mut *pos_points;
            for pair in pos_pairs {
                let (pts, tail) = rest.split_at_mut(pair.len as usize);
                rest = tail;
                changed |= solve_pos_pair_general(pair, pts, corr).0;
            }
            if !changed { break; }
        }
        return false;
    };

    gs.gates.clear();
    gs.gates.reserve(pos_pairs.len());
    let mut changed = sweep_external_packed::<true>(external, &[], corr, false, Some((gs.body_ver, gs.ver)));
    let mut clean_pairs = 0usize;
    let mut rest = &mut *pos_points;
    for pair in pos_pairs {
        let (pts, tail) = rest.split_at_mut(pair.len as usize);
        rest = tail;
        let (active, wrote) = solve_pos_pair_general(pair, pts, corr);
        let a = pair.a;
        let b = pair.b;
        if wrote {
            *gs.ver += 1;
            if pair.flags & DYN_A != 0 { gs.body_ver[a as usize] = *gs.ver; }
            if pair.flags & DYN_B != 0 { gs.body_ver[b as usize] = *gs.ver; }
        }
        changed |= active;
        let (va, vb) = if !active {
            clean_pairs += 1;
            (gs.body_ver[a as usize], gs.body_ver[b as usize])
        } else {
            (UNVERIFIED, UNVERIFIED)
        };
        gs.gates.push(PairGate { a, b, va, vb });
    }
    if !changed { return true; }
    if clean_pairs * 16 < pos_pairs.len() {
        for sweep in 1..POSITION_SWEEPS {
            let mut sc = sweep_external_packed::<true>(external, &[], corr, sweep + 1 == POSITION_SWEEPS, None);
            let mut rest = &mut *pos_points;
            for pair in pos_pairs {
                let (pts, tail) = rest.split_at_mut(pair.len as usize);
                rest = tail;
                sc |= solve_pos_pair_general(pair, pts, corr).0;
            }
            if !sc { break; }
        }
        return false;
    }
    for sweep in 1..POSITION_SWEEPS {
        let mut sweep_changed = sweep_external_packed::<true>(external, &[], corr, sweep + 1 == POSITION_SWEEPS, Some((gs.body_ver, gs.ver)));
        let mut skipped = 0usize;
        let mut rest = &mut *pos_points;
        for (pair, gate) in pos_pairs.iter().zip(gs.gates.iter_mut()) {
            let (pts, tail) = rest.split_at_mut(pair.len as usize);
            rest = tail;
            let a = gate.a as usize;
            let b = gate.b as usize;
            if gate.va == gs.body_ver[a] && gate.vb == gs.body_ver[b] {
                skipped += 1;
                continue;
            }
            let (active, wrote) = solve_pos_pair_general(pair, pts, corr);
            if active {
                sweep_changed = true;
                if wrote {
                    *gs.ver += 1;
                    if pair.flags & DYN_A != 0 { gs.body_ver[a] = *gs.ver; }
                    if pair.flags & DYN_B != 0 { gs.body_ver[b] = *gs.ver; }
                }
                gate.va = UNVERIFIED;
            } else {
                gate.va = gs.body_ver[a];
                gate.vb = gs.body_ver[b];
            }
        }
        if !sweep_changed { break; }
        if sweep == 1 && skipped * 32 < pos_pairs.len() {
            for s in 2..POSITION_SWEEPS {
                let mut sc = sweep_external_packed::<true>(external, &[], corr, s + 1 == POSITION_SWEEPS, None);
                let mut rest = &mut *pos_points;
                for pair in pos_pairs {
                    let (pts, tail) = rest.split_at_mut(pair.len as usize);
                    rest = tail;
                    sc |= solve_pos_pair_general(pair, pts, corr).0;
                }
                if !sc { break; }
            }
            return false;
        }
    }
    true
}

/// Compact 1-dynamic-body external equation solved in CPU registers when all external rows are
/// uncoupled (zero contacts, at most one dynamic body per row, contiguous per body).
#[derive(Clone, Copy)]
struct SingleEq {
    row_index: usize,
    jl: Vec3,
    ja: Vec3,
    rl: Vec3,
    ra: Vec3,
    target: f32,
    min_impulse: f32,
    max_impulse: f32,
    mass: f32,
    impulse: f32,
    /// Precomputed static partner velocity dot products when the static partner moves (conveyor).
    static_lin: f32,
    static_ang: f32,
    /// 0 = no moving static partner, 1 = moving static partner is A, 2 = moving static partner is B.
    static_mode: u8,
}

#[derive(Default)]
#[doc(hidden)]
pub struct Equations {
    #[doc(hidden)]
    pub pairs: Vec<ContactPair>,
    #[doc(hidden)]
    pub pair_save: Vec<PairSave>,
    #[doc(hidden)]
    pub points: Vec<ContactPoint>,
    #[doc(hidden)]
    pub pos_pairs: Vec<PosPair>,
    #[doc(hidden)]
    pub pos_points: Vec<PosPoint>,
    #[doc(hidden)]
    pub external: Vec<(usize, ExternalEquation)>,
    #[doc(hidden)]
    pub impulse_blocks: Vec<ImpulseBlock>,
    direct: Direct,
    #[doc(hidden)]
    pub gates: Vec<PairGate>,
    #[doc(hidden)]
    pub pos_gates: Vec<PairGate>,
    #[doc(hidden)]
    pub body_ver: Vec<u32>,
    #[doc(hidden)]
    pub ver_counter: u32,
    vel_skip_gate: u8,
    pos_skip_gate: u8,
    vel_scratch: Vec<BodyVel>,
    corr_scratch: Vec<BodyVel>,
    touch_stamp: Vec<u32>,
    touch_epoch: u32,
    touched: Vec<u32>,
}

/// Consecutive orthogonal rows share one impulse radius. The scalar row and LDL layouts stay unchanged.
#[doc(hidden)]
pub struct ImpulseBlock {
    first: usize,
    width: usize,
    inverse: Mat3,
}

#[doc(hidden)]
pub fn prepare_impulse_blocks(external: &[(usize, ExternalEquation)], blocks: &mut Vec<ImpulseBlock>) {
    blocks.clear();
    for (first, (ordinal, head)) in external.iter().enumerate() {
        let width = head.row.magnitude_axes as usize;
        if width < 2 { continue; }
        let Some(group) = external.get(first..first + width) else { continue };
        // A nonfinite source row can be rejected before this batch is built.
        // Its neighbours must never couple to a different drive in its place.
        if !group.iter().enumerate().skip(1).all(|(i, (index, equation))| *index == ordinal + i && equation.row.magnitude_axes == 0) { continue; }
        let mut columns = [Vec3::X, Vec3::Y, Vec3::Z];
        let mut diagonal = Vec3::ZERO;
        let mut coupled = false;
        for (i, (_, equation)) in group.iter().enumerate() {
            diagonal[i] = equation.mass;
            // The scalar effective mass already includes this row's compliance.
            columns[i][i] = if equation.mass > 0.0 { equation.mass.recip() } else { 0.0 };
            for (j, (_, other)) in group.iter().enumerate().skip(i + 1) {
                let cross: f32 = other.row.jacobian.iter().zip(&equation.response)
                    .map(|(jacobian, response)| jacobian.linear.dot(response.linear) + jacobian.angular.dot(response.angular)).sum();
                columns[i][j] = cross;
                columns[j][i] = cross;
                coupled |= cross != 0.0;
            }
        }
        let mut inverse = Mat3::from_diagonal(diagonal);
        if coupled {
            let matrix = Mat3::from_cols(columns[0], columns[1], columns[2]);
            if matrix.determinant() > 0.0 {
                let full = matrix.inverse();
                if full.is_finite() { inverse = full; }
            }
        }
        blocks.push(ImpulseBlock { first, width, inverse });
    }
}

#[derive(Default)]
struct NarrowChunk {
    pairs: Vec<ContactPair>,
    pair_save: Vec<PairSave>,
    points: Vec<ContactPoint>,
    pos_pairs: Vec<PosPair>,
    pos_points: Vec<PosPoint>,
    hits: Vec<Hit>,
}

type NarrowWork<'a> = (usize, &'a mut [(Pair, Cache)], &'a mut NarrowChunk);

#[derive(Default)]
#[doc(hidden)]
pub struct NarrowScratch {
    weights: Vec<u16>,
    chunks: Vec<NarrowChunk>,
    cached_step: u64,
    max_pair_weight: u16,
    #[doc(hidden)]
    pub last_chunks: usize,
}

#[derive(Default)]
#[doc(hidden)]
pub struct Solver {
    equations: Equations,
    spheres: Vec<spheres::Contact>,
    patches: Vec<patch::Contact>,
    rails: Vec<(usize, ExternalEquation)>,
    #[doc(hidden)]
    pub narrow: NarrowScratch,
    #[doc(hidden)]
    pub parallel: Parallel,
    body_stamp: Vec<u32>,
    stamp: u32,
    single_eqs: Vec<SingleEq>,
    symbols: SymbolPool,
    stiffness: super::stiffness::PointStiffness,
}

#[inline]
fn pair_work(a: &Shape, b: &Shape) -> u16 {
    match (a, b) {
        (Shape::Ball { .. }, Shape::Ball { .. }) => 4,
        (Shape::Ball { .. }, Shape::Box { .. }) | (Shape::Box { .. }, Shape::Ball { .. }) => 6,
        (Shape::Ball { .. }, Shape::Cylinder { .. }) | (Shape::Cylinder { .. }, Shape::Ball { .. }) => 12,
        (Shape::Box { half: a }, Shape::Box { half: b }) => {
            // Mirrors `collide::boxes::oriented`: high-aspect pairs bail out to f64 SAT (~10-15x cost).
            if a.max_element().max(b.max_element()) > 128.0 * a.min_element().min(b.min_element()) {
                300
            } else {
                28
            }
        }
        (Shape::Ball { .. }, _) | (_, Shape::Ball { .. }) => 44,
        (Shape::Cylinder { .. }, Shape::Cylinder { .. }) => 64,
        _ => 400,
    }
}

/// Sound upper bound on `pair_work(a, b)` over all active pairs in `bodies`, computed at most once
/// per step so small Ball/Box scenes skip scanning `contacts.current` on every substep.
fn scene_max_pair_weight(bodies: &Bodies) -> u16 {
    let mut has_ball = false;
    let mut has_box = false;
    let mut has_dyn_box = false;
    let mut has_cyl = false;
    let mut cyl_count = 0usize;
    let mut has_complex = false;
    let mut max_box_half = 0.0f32;
    let mut min_box_half = f32::INFINITY;
    for shape in &bodies.shapes {
        match &shape.shape {
            Shape::Ball { .. } => has_ball = true,
            Shape::Box { half } => {
                has_box = true;
                if bodies.inv_mass[shape.body] > 0.0 {
                    has_dyn_box = true;
                }
                max_box_half = max_box_half.max(half.max_element());
                min_box_half = min_box_half.min(half.min_element());
            }
            Shape::Cylinder { .. } => {
                has_cyl = true;
                cyl_count += 1;
            }
            _ => has_complex = true,
        }
    }
    if has_complex {
        return 400;
    }
    if has_cyl && (has_box || cyl_count >= 2) {
        return if has_box { 400 } else { 64 };
    }
    if has_dyn_box {
        return if max_box_half > 128.0 * min_box_half { 300 } else { 28 };
    }
    if has_cyl && has_ball {
        return 12;
    }
    if has_box && has_ball {
        return 6;
    }
    4
}

#[cfg(target_arch = "x86_64")]
#[doc(hidden)]
pub mod simd_isa {
    /// Proof token that AVX2 support was verified at runtime via `is_x86_feature_detected!("avx2")`.
    /// Private inner `bool` ensures no caller outside this module can forge `has_avx2() == true`.
    #[derive(Clone, Copy)]
    pub struct Avx2Support(pub(crate) bool);

    impl Avx2Support {
        #[inline]
        pub fn detect() -> Self {
            Self(std::arch::is_x86_feature_detected!("avx2"))
        }

        #[doc(hidden)]
        #[inline]
        pub const fn sse2_only() -> Self {
            Self(false)
        }

        #[inline]
        pub(super) const fn has_avx2(self) -> bool {
            self.0
        }
    }
}

#[derive(Clone, Copy)]
struct StepParams {
    tick: Substep,
    #[cfg(target_arch = "x86_64")]
    simd: simd_isa::Avx2Support,
}

#[doc(hidden)]
pub struct ContactOut<'a> {
    #[doc(hidden)]
    pub pairs: &'a mut Vec<ContactPair>,
    #[doc(hidden)]
    pub pair_save: &'a mut Vec<PairSave>,
    #[doc(hidden)]
    pub points: &'a mut Vec<ContactPoint>,
    #[doc(hidden)]
    pub pos_pairs: &'a mut Vec<PosPair>,
    #[doc(hidden)]
    pub pos_points: &'a mut Vec<PosPoint>,
}

/// Cold scalar builder for rigid pairs that cannot use the SIMD fast path (moving conveyors,
/// non-finite offsets, or non-x86 targets). Kept `#[inline(never)]` so `collide_pair` stays free
/// of a 704-byte stack staging buffer.
#[inline(never)]
#[doc(hidden)]
pub fn push_pair_points_general(
    pb: &PairBuild,
    bodies: &Bodies,
    manifold: &Manifold,
    warm_points: &[Impulse],
    out: &mut ContactOut<'_>,
) {
    let len = manifold.len as usize;
    if len == 0 { return; }
    let pos_i = bodies.pos[pb.i];
    let pos_j = bodies.pos[pb.j];

    let mut pts_buf = [ContactPoint {
        n_ang_j_xy: Vec4::ZERO,
        n_ang_r_xy: Vec4::ZERO,
        n_ang_zr: Vec4::ZERO,
        n_target: 0.0,
        n_mass: 0.0,
        n_impulse: 0.0,
        n_softness: 0.0,
        t0_ang_j_xy: Vec4::ZERO,
        t1_ang_j_xy: Vec4::ZERO,
        t0_ang_zr: Vec4::ZERO,
        t1_ang_zr: Vec4::ZERO,
        t0_ang_r_xy: Vec4::ZERO,
        t1_ang_r_xy: Vec4::ZERO,
        t_mass: 0.0,
        t_softness: 0.0,
        t_impulse: [0.0; 2],
    }; 4];
    let mut biases = [0.0f32; 4];
    let mut corr_masses = [0.0f32; 4];
    let mut flags_buf = [0u8; 4];
    let mut same_flags = true;
    let mut pos_count = 0usize;

    for (point, p) in manifold.points[..len].iter().enumerate() {
        let offsets = [p.pos - pos_i, p.pos - pos_j];
        let warm = warm_points[point];
        let (pt, bias, corr_mass, flags, _) = pb.build_point_scalar(bodies, offsets, p.depth, warm, None, None);
        assert!(
            flags & SOFT != 0 || (pt.n_softness == 0.0 && pt.t_softness == 0.0),
            "non-soft rigid point must have zero softness"
        );
        pts_buf[point] = pt;
        biases[point] = bias;
        corr_masses[point] = corr_mass;
        flags_buf[point] = flags;
        if flags != flags_buf[0] {
            same_flags = false;
        }
        if bias > 0.0 {
            pos_count += 1;
        }
    }

    let normal_friction = Vec4::new(pb.normal.x, pb.normal.y, pb.normal.z, pb.friction);
    let t1_inva = Vec4::new(pb.t1.x, pb.t1.y, pb.t1.z, pb.inv_ma);
    let t2_invb = Vec4::new(pb.t2.x, pb.t2.y, pb.t2.z, pb.inv_mb);
    let normal_inva = Vec4::new(pb.normal.x, pb.normal.y, pb.normal.z, pb.inv_ma);

    if same_flags {
        let point_start = out.points.len() as u32;
        out.points.extend_from_slice(&pts_buf[..len]);
        out.pairs.push(ContactPair {
            normal_friction,
            t1_inva,
            t2_invb,
            a: pb.i as u32,
            b: pb.j as u32,
            point_start,
            len: len as u8,
            flags: flags_buf[0],
            _pad: [0; 2],
        });
        out.pair_save.push(PairSave { pair: pb.pair as u32, features: SavedFeatures::Consecutive(0) });

        if pos_count > 0 {
            for k in 0..len {
                if biases[k] > 0.0 {
                    let pt = &pts_buf[k];
                    out.pos_points.push(PosPoint {
                        n_ang_j_xy: pt.n_ang_j_xy,
                        n_ang_r_xy: pt.n_ang_r_xy,
                        n_ang_zr: pt.n_ang_zr,
                        bias: biases[k],
                        n_mass: corr_masses[k],
                        correction: 0.0,
                        _pad: 0.0,
                    });
                }
            }
            out.pos_pairs.push(PosPair {
                normal_inva,
                inv_mb: pb.inv_mb,
                a: pb.i as u32,
                b: pb.j as u32,
                len: pos_count as u8,
                flags: flags_buf[0],
                _pad: [0; 2],
            });
        }
    } else {
        for k in 0..len {
            let point_start = out.points.len() as u32;
            out.points.push(pts_buf[k]);
            out.pairs.push(ContactPair {
                normal_friction,
                t1_inva,
                t2_invb,
                a: pb.i as u32,
                b: pb.j as u32,
                point_start,
                len: 1,
                flags: flags_buf[k],
                _pad: [0; 2],
            });
            out.pair_save.push(PairSave { pair: pb.pair as u32, features: SavedFeatures::Consecutive(k as u8) });
            if biases[k] > 0.0 {
                let pt = &pts_buf[k];
                out.pos_points.push(PosPoint {
                    n_ang_j_xy: pt.n_ang_j_xy,
                    n_ang_r_xy: pt.n_ang_r_xy,
                    n_ang_zr: pt.n_ang_zr,
                    bias: biases[k],
                    n_mass: corr_masses[k],
                    correction: 0.0,
                    _pad: 0.0,
                });
                out.pos_pairs.push(PosPair {
                    normal_inva,
                    inv_mb: pb.inv_mb,
                    a: pb.i as u32,
                    b: pb.j as u32,
                    len: 1,
                    flags: flags_buf[k],
                    _pad: [0; 2],
                });
            }
        }
    }
}

struct SpecialContext {
    center: Option<FaceResultant>,
    has_impulse: bool,
    fresh_box_face: bool,
}

/// Cold scalar builder for CORE special-case manifolds: `centered_face`, deferred `drive_samples`
/// impulses, compliant sliding impacts (`impact_axis.is_some()`), and `seed_sliding_corner` on
/// fresh multi-point box faces.
#[inline(never)]
fn push_pair_points_special(
    pb: &PairBuild,
    bodies: &Bodies,
    manifold: &Manifold,
    cache: &Cache,
    ctx: SpecialContext,
    out: &mut ContactOut<'_>,
) {
    let SpecialContext { center, has_impulse, fresh_box_face } = ctx;
    let points = &manifold.points[..cache.len];
    let count = if center.is_some() { 1 } else { points.len() };
    if count == 0 { return; }

    struct Staged {
        pair: ContactPair,
        features: SavedFeatures,
        pt: ContactPoint,
        bias: f32,
        corr_mass: f32,
        normal: Vec3,
        t1: Vec3,
        n_ang_j: [Vec3; 2],
        n_ang_r: [Vec3; 2],
        t0_ang_j: [Vec3; 2],
        t0_ang_r: [Vec3; 2],
    }

    let mut staged: Vec<Staged> = Vec::with_capacity(count);
    let mut any_soft = false;

    for (point, p) in points[..count].iter().enumerate() {
        let at = center.map_or(p.pos, |result| result.at);
        let offsets = [at - bodies.pos[pb.i], at - bodies.pos[pb.j]];
        let incoming = bodies.incoming_at(pb.j, offsets[1]) - bodies.incoming_at(pb.i, offsets[0]);
        let approach = incoming.dot(pb.normal);
        let impact_axis = if p.depth >= 0.0 && approach <= -BOUNCE_SPEED {
            let slip = pb.normal.cross(incoming.cross(pb.normal));
            if slip.length_squared() > 1e-12 * incoming.length_squared() { slip.try_normalize() } else { None }
        } else {
            None
        };
        let mut warm = cache.points[point];
        if center.is_some() {
            for corner in &cache.points[1..cache.len] {
                warm.normal += corner.normal;
                warm.tangent += corner.tangent;
            }
        }
        let features = center.map_or(SavedFeatures::Consecutive(point as u8), |result| SavedFeatures::EqualShares(result.corners));
        let sliding;
        let active_pb = if let Some(axis) = impact_axis {
            any_soft = true;
            sliding = PairBuild::new(
                bodies,
                [pb.i, pb.j],
                [pb.normal, axis, Vec3::ZERO],
                (pb.friction, pb.elasticity),
                pb.normal_acceleration,
                pb.recovery,
                (pb.dt, pb.pair),
            );
            &sliding
        } else {
            pb
        };
        let override_before = (has_impulse && impact_axis.is_none() && p.depth >= 0.0).then_some(approach);
        let (pt, bias, corr_mass, flags, ang) =
            active_pb.build_point_scalar(bodies, offsets, p.depth, warm, impact_axis.map(|_| approach), override_before);
        assert!(
            flags & SOFT != 0 || (pt.n_softness == 0.0 && pt.t_softness == 0.0),
            "non-soft rigid point must have zero softness"
        );
        let pair = ContactPair {
            normal_friction: Vec4::new(active_pb.normal.x, active_pb.normal.y, active_pb.normal.z, active_pb.friction),
            t1_inva: Vec4::new(active_pb.t1.x, active_pb.t1.y, active_pb.t1.z, active_pb.inv_ma),
            t2_invb: Vec4::new(active_pb.t2.x, active_pb.t2.y, active_pb.t2.z, active_pb.inv_mb),
            a: active_pb.i as u32,
            b: active_pb.j as u32,
            point_start: 0,
            len: 1,
            flags,
            _pad: [0; 2],
        };
        staged.push(Staged {
            pair,
            features,
            pt,
            bias,
            corr_mass,
            normal: active_pb.normal,
            t1: active_pb.t1,
            n_ang_j: ang[0],
            n_ang_r: ang[1],
            t0_ang_j: ang[2],
            t0_ang_r: ang[3],
        });
    }

    // A single corner can carry a sliding impact if its impulse leaves the rest of the
    // face separating. Seed that coupled normal/friction solution before the ordinary sweeps.
    if fresh_box_face && count > 1 && any_soft {
        let speed_axis = |st: &Staged, axis: Vec3, ang_j: [Vec3; 2]| -> f32 {
            let a = st.pair.a as usize;
            let b = st.pair.b as usize;
            match st.pair.flags & (ZERO_A | ZERO_B) {
                ZERO_B => (-axis).dot(bodies.velocity.linear[a]) + ang_j[0].dot(bodies.velocity.spin[a]),
                ZERO_A => axis.dot(bodies.velocity.linear[b]) + ang_j[1].dot(bodies.velocity.spin[b]),
                _ => (-axis).dot(bodies.velocity.linear[a]) + ang_j[0].dot(bodies.velocity.spin[a])
                    + axis.dot(bodies.velocity.linear[b]) + ang_j[1].dot(bodies.velocity.spin[b]),
            }
        };
        let normal_response = |st: &Staged, axis: Vec3, angular: [Vec3; 2]| -> f32 {
            st.normal.dot(axis) * (st.pair.t1_inva.w + st.pair.t2_invb.w)
                + st.n_ang_j[0].dot(angular[0]) + st.n_ang_j[1].dot(angular[1])
        };
        for i in 0..staged.len() {
            let row = &staged[i];
            if row.pt.t_softness == 0.0 { continue; }
            let n = row.pt.n_target - speed_axis(row, row.normal, row.n_ang_j);
            let t = -speed_axis(row, row.t1, row.t0_ang_j);
            let cross = normal_response(row, row.t1, row.t0_ang_r);
            let determinant = 1.0 - cross * cross * row.pt.n_mass * row.pt.t_mass;
            if determinant <= 0.0 { continue; }
            let normal = (n - cross * row.pt.t_mass * t) * row.pt.n_mass / determinant;
            let tangent = (t - cross * normal) * row.pt.t_mass;
            if !(normal.is_finite() && normal > 0.0 && tangent.abs() <= row.pair.normal_friction.w * normal) { continue; }
            let separates = staged.iter().enumerate().all(|(j, other)| {
                i == j || {
                    let speed = speed_axis(other, other.normal, other.n_ang_j);
                    speed + normal_response(other, row.normal, row.n_ang_r) * normal
                        + normal_response(other, row.t1, row.t0_ang_r) * tangent >= other.pt.n_target
                }
            });
            if separates {
                staged[i].pt.n_impulse = normal;
                staged[i].pt.t_impulse = [tangent, 0.0];
                break;
            }
        }
    }

    for mut st in staged {
        let point_start = out.points.len() as u32;
        st.pair.point_start = point_start;
        out.points.push(st.pt);
        out.pairs.push(st.pair);
        out.pair_save.push(PairSave { pair: pb.pair as u32, features: st.features });
        if st.bias > 0.0 {
            out.pos_points.push(PosPoint {
                n_ang_j_xy: st.pt.n_ang_j_xy,
                n_ang_r_xy: st.pt.n_ang_r_xy,
                n_ang_zr: st.pt.n_ang_zr,
                bias: st.bias,
                n_mass: st.corr_mass,
                correction: 0.0,
                _pad: 0.0,
            });
            out.pos_pairs.push(PosPair {
                normal_inva: Vec4::new(st.normal.x, st.normal.y, st.normal.z, st.pair.t1_inva.w),
                inv_mb: st.pair.t2_invb.w,
                a: st.pair.a,
                b: st.pair.b,
                len: 1,
                flags: st.pair.flags,
                _pad: [0; 2],
            });
        }
    }
}

#[inline(always)]
#[doc(hidden)]
pub fn push_pair_points(
    pb: &PairBuild,
    bodies: &Bodies,
    manifold: &Manifold,
    warm_points: &[Impulse],
    out: &mut ContactOut<'_>,
    #[cfg(target_arch = "x86_64")] simd: simd_isa::Avx2Support,
) {
    #[cfg(target_arch = "x86_64")]
    {
        let len = manifold.len as usize;
        let pos_i = bodies.pos[pb.i];
        let pos_j = bodies.pos[pb.j];
        if pair_mode(pb.flags) != PairMode::General
            && pb.axes_finite
            && manifold.points[..len].iter().all(|p| (p.pos - pos_i).is_finite() && (p.pos - pos_j).is_finite())
        {
            if simd.has_avx2() {
                // Safety: `Avx2Support` can only hold `true` via `is_x86_feature_detected!("avx2")`.
                unsafe { simd_x86::avx2::push_pair_points_fast(pb, bodies, manifold, warm_points, out); }
            } else {
                // Safety: SSE2 is baseline on all `x86_64` targets.
                unsafe { simd_x86::sse2::push_pair_points_fast(pb, bodies, manifold, warm_points, out); }
            }
            return;
        }
    }
    push_pair_points_general(pb, bodies, manifold, warm_points, out);
}

#[derive(Clone, Copy)]
struct Hit {
    ends: [usize; 2],
    rule: Rule,
}

#[derive(Clone, Copy)]
enum Rule {
    General,
    Support(face::Response),
    Spheres(spheres::Sample),
    Patch(patch::Sample),
}

impl Hit {
    fn apply(self, bodies: &mut Bodies, islands: &mut Islands, spheres: &mut Vec<spheres::Contact>, patches: &mut Vec<patch::Contact>) {
        let [i, j] = self.ends;
        if bodies.inv_mass[i] > 0.0 && bodies.inv_mass[j] > 0.0 { islands.join(i, j); }
        let level = matches!(self.rule, Rule::Support(s) if s.level_support);
        bodies.meta[i].level_support = level && bodies.inv_mass[i] > 0.0;
        bodies.meta[j].level_support = level && bodies.inv_mass[j] > 0.0;
        match self.rule {
            Rule::General => {}
            Rule::Support(response) => response.apply(bodies, if bodies.inv_mass[i] > 0.0 { i } else { j }),
            Rule::Spheres(contact) => spheres.push(spheres::Contact::new(bodies, self.ends, contact)),
            Rule::Patch(sample) => sample.append(bodies, patches),
        }
        bodies.meta[i].contact = true;
        bodies.meta[j].contact = true;
    }
}

#[inline(always)]
fn collide_pair(
    bodies: &Bodies,
    pair_index: usize,
    pair: Pair,
    cache: &mut Cache,
    step: StepParams,
    manifold: &mut Manifold,
    out: &mut ContactOut<'_>,
) -> Option<Hit> {
    let (a, b) = (&bodies.shapes[pair.0], &bodies.shapes[pair.1]);
    let (i, j) = (a.body, b.body);
    let (stride, dt) = step.tick.pair(bodies, [i, j])?;
    let gravity_step = step.tick.gravity * dt;
    let mut poses = [&a.pose, &b.pose];
    let prior;
    if cache.len != 0 && (bodies.meta[i].driven_rate.interrupted_width != 0 || bodies.meta[j].driven_rate.interrupted_width != 0) {
        // Reuse world witnesses for the interrupted solve. The incoming
        // pair is new and uses the intermediate poses instead.
        prior = [a, b].map(|s| {
            let m = &bodies.meta[s.body];
            if m.driven_rate.interrupted_width == 0 { return s.pose; }
            let (pos, rotation) = m.driven_rate.origin;
            super::collide::Pose { pos, rot: Mat3::from_quat(rotation) }.compose(s.from_body)
        });
        poses = [&prior[0], &prior[1]];
    }
    if !bodies.waking.is_empty() && let Ok(k) = bodies.waking.binary_search_by_key(&pair, |row| row.0) {
        poses[usize::from(bodies.inv_mass[i] > 0.0)] = &bodies.waking[k].1;
        *cache = bodies.waking[k].2;
    }
    if !super::collide::manifold::<true>(&a.shape, poses[0], &b.shape, poses[1], MARGIN, manifold)
        || !manifold.normal.is_finite() || manifold.len == 0
        || manifold.points[..manifold.len as usize].iter().any(|p| !p.pos.is_finite() || !p.depth.is_finite())
    {
        cache.len = 0;
        cache.face_depth = None;
        cache.underside = false;
        return None;
    }
    if cache.len == 0 && matches!((&a.shape, &b.shape), (Shape::Box { .. }, Shape::Box { .. }))
        && unloaded_face(bodies, [i, j], manifold)
    {
        if manifold.normal.y.abs() == 1.0 { cache.face_depth = Some(0.0); }
        return None;
    }
    let ends = [i, j];
    if let Some(support) = face::solve(bodies, pair, poses, manifold, cache, stride, dt) {
        return Some(Hit { ends, rule: Rule::Support(support) });
    }
    if let Some(sample) = patch::sample(bodies, pair, pair_index, manifold, cache, stride, dt) {
        return Some(Hit { ends, rule: Rule::Patch(sample) });
    }
    if let Some(contact) = spheres::sample(bodies, pair, pair_index, manifold, cache, stride, dt) {
        return Some(Hit { ends, rule: Rule::Spheres(contact) });
    }
    if cache.face_dt != 0.0 {
        // A box has a different tangent basis and effective mass. A
        // sphere's scalar normal impulse remains a valid warm start.
        if cache.len != 1 { cache.len = 0; }
        cache.face_dt = 0.0;
        cache.face_bias = 0.0;
    }
    let hit = Hit { ends, rule: Rule::General };
    let (friction, elasticity) = a.material.combine(b.material);
    let normal = manifold.normal;
    let normal_acceleration = match (bodies.inv_mass[i] > 0.0, bodies.inv_mass[j] > 0.0) {
        (true, false) => -normal.dot(gravity_step),
        (false, true) => normal.dot(gravity_step),
        _ => 0.0,
    };
    let t1 = normal.any_orthonormal_vector();
    let t2 = normal.cross(t1);
    let recovery = match (stride, manifold.len, &a.shape, &b.shape) {
        // In two 0.747 overlap takes a fresh four-corner box face retained 0.306577 of
        // excess depth after one fine tick. The next five retained 0.00292919 together.
        (1, 4, Shape::Box { .. }, Shape::Box { .. }) if bodies.inv_mass[i] == 0.0 || bodies.inv_mass[j] == 0.0 => {
            if cache.len == 0 { 1.0 - 0.306577 } else { 1.0 - 0.3114 }
        }
        (1, ..) => RECOVERY,
        _ => COARSE_RECOVERY,
    };
    let fresh_box_face = cache.len == 0 && manifold.len > 1
        && matches!((&a.shape, &b.shape), (Shape::Box { .. }, Shape::Box { .. }));
    cache.refresh(manifold, &a.pose, &b.pose, SLOP);
    let len = cache.len;
    if len == 0 {
        return Some(hit);
    }
    let center = if matches!((&a.shape, &b.shape), (Shape::Box { .. }, Shape::Box { .. })) {
        centered_face(bodies, [i, j], manifold)
    } else {
        None
    };
    let pair_build = PairBuild::new(
        bodies,
        [i, j],
        [normal, t1, t2],
        (friction, elasticity),
        normal_acceleration,
        recovery,
        (dt, pair_index),
    );
    let has_impulse = ends.iter().any(|&id| bodies.drive_samples.at_physical_start(id, bodies.meta[id].root, step.tick.index).is_some());

    if center.is_none() && !has_impulse {
        let pos_i = bodies.pos[i];
        let pos_j = bodies.pos[j];
        let (v_lin_i, v_spin_i) = if bodies.inv_mass[i] == 0.0 {
            (bodies.velocity.linear[i], bodies.velocity.spin[i])
        } else {
            (bodies.before_contact_forces.linear[i], bodies.before_contact_forces.spin[i])
        };
        let (v_lin_j, v_spin_j) = if bodies.inv_mass[j] == 0.0 {
            (bodies.velocity.linear[j], bodies.velocity.spin[j])
        } else {
            (bodies.before_contact_forces.linear[j], bodies.before_contact_forces.spin[j])
        };
        let mut any_impact = false;
        for p in &manifold.points[..len] {
            if p.depth >= 0.0 {
                let incoming = (v_lin_j + v_spin_j.cross(p.pos - pos_j)) - (v_lin_i + v_spin_i.cross(p.pos - pos_i));
                if incoming.dot(normal) <= -BOUNCE_SPEED {
                    let slip = normal.cross(incoming.cross(normal));
                    if slip.length_squared() > 1e-12 * incoming.length_squared() && slip.try_normalize().is_some() {
                        any_impact = true;
                        break;
                    }
                }
            }
        }
        if !any_impact {
            push_pair_points(
                &pair_build,
                bodies,
                manifold,
                &cache.points[..len],
                out,
                #[cfg(target_arch = "x86_64")]
                step.simd,
            );
            return Some(hit);
        }
    }

    push_pair_points_special(&pair_build, bodies, manifold, cache, SpecialContext { center, has_impulse, fresh_box_face }, out);
    Some(hit)
}

impl Solver {
    pub fn step(&mut self, bodies: &mut Bodies, contacts: &mut Contacts, islands: &mut Islands, rows: &mut [Row], point_starts: &[usize], tick: Substep) {
        if point_starts.is_empty() && contacts.current.is_empty() && !rows.is_empty() && self.solve_uncoupled_external(bodies, rows, tick) {
            return;
        }
        self.stiffness.apply(bodies, rows, point_starts, tick);
        self.equations.clear();
        for (index, row) in rows.iter_mut().enumerate() {
            let [a, b] = row.bodies;
            let finite = row.valid();
            if !finite || !bodies.live(a) || !bodies.live(b) || bodies.meta[a].world != bodies.meta[b].world || bodies.meta[a].held || bodies.meta[b].held
                || !bodies.meta[a].prepared && !bodies.meta[b].prepared
                || (bodies.inv_mass[a] == 0.0 && bodies.inv_mass[b] == 0.0)
            {
                row.impulse = 0.0;
                continue;
            }
            let Some((_, dt)) = tick.pair(bodies, [a, b]) else { continue };
            bodies.meta[a].constrained = true;
            bodies.meta[b].constrained = true;
            if bodies.inv_mass[a] > 0.0 && bodies.inv_mass[b] > 0.0 { islands.join(a, b); }
            let mut constraint = *row;
            if a == b {
                let [first, second] = constraint.jacobian;
                constraint.jacobian = [Jacobian { linear: first.linear + second.linear, angular: first.angular + second.angular }, Jacobian::default()];
            }
            self.equations.external.push((index, ExternalEquation::new(constraint, bodies, dt)));
            if row.midpoint_axis == 3 { condition_midpoint_block(&mut self.equations.external); }
        }
        let step = StepParams {
            tick,
            #[cfg(target_arch = "x86_64")]
            simd: simd_isa::Avx2Support::detect(),
        };
        if !self.narrowphase_parallel(bodies, contacts, islands, step) {
            let mut manifold = Manifold::default();
            let mut out = ContactOut {
                pairs: &mut self.equations.pairs,
                pair_save: &mut self.equations.pair_save,
                points: &mut self.equations.points,
                pos_pairs: &mut self.equations.pos_pairs,
                pos_points: &mut self.equations.pos_points,
            };
            for (pair_index, (pair, cache)) in contacts.current.iter_mut().enumerate() {
                if let Some(hit) = collide_pair(bodies, pair_index, *pair, cache, step, &mut manifold, &mut out) {
                    hit.apply(bodies, islands, &mut self.spheres, &mut self.patches);
                }
            }
        }
        spheres::solve(bodies, contacts, &mut self.spheres);
        patch::solve(bodies, contacts, &mut self.patches, &mut self.equations.external, &mut self.rails, rows);
        if !self.parallel.solve(
            bodies,
            islands,
            &mut self.equations,
            contacts,
            rows,
            &mut self.symbols,
        ) {
            self.equations.acquire_symbols(&mut self.symbols);
            self.equations.solve(
                &mut bodies.velocity,
                &mut bodies.correction,
                #[cfg(target_arch = "x86_64")]
                step.simd,
            );
            self.equations.release_symbols(&mut self.symbols);
            self.equations.save(contacts, rows);
        }
        if !point_starts.is_empty() { self.stiffness.restore_inertia(bodies); }
    }

    #[inline(never)]
    fn narrowphase_parallel(&mut self, bodies: &mut Bodies, contacts: &mut Contacts, islands: &mut Islands, step: StepParams) -> bool {
        if crate::testing::on() { self.narrow.last_chunks = 0; }
        let pair_count = contacts.current.len();
        if pair_count < parallel::NARROW_MIN_PAIRS {
            return false;
        }
        let max_workers = parallel::active_workers();
        if max_workers < 2 {
            return false;
        }
        let sid = parallel::step_id();
        if sid == 0 || sid != self.narrow.cached_step {
            self.narrow.max_pair_weight = scene_max_pair_weight(bodies);
            self.narrow.cached_step = sid;
        }
        if pair_count.saturating_mul(self.narrow.max_pair_weight as usize) < parallel::NARROW_MIN_TOTAL_WORK {
            return false;
        }
        self.narrow.weights.clear();
        self.narrow.weights.reserve(pair_count);
        let mut total_work = 0usize;
        for (pair, _) in &contacts.current {
            let w = pair_work(&bodies.shapes[pair.0].shape, &bodies.shapes[pair.1].shape);
            self.narrow.weights.push(w);
            total_work += w as usize;
        }
        let plan = parallel::plan_narrowphase(total_work, pair_count, max_workers);
        if plan.workers < 2 {
            return false;
        }
        // Partition `0..pair_count` into work-balanced contiguous slices preserving exact pair order.
        let target_chunks = plan.chunks.min(parallel::MAX_CHUNKS).min(pair_count);
        let mut bounds = [(0usize, 0usize); parallel::MAX_CHUNKS];
        let mut actual_chunks = 0usize;
        let mut start = 0usize;
        let mut acc = 0usize;
        for (idx, &w) in self.narrow.weights.iter().enumerate() {
            acc += w as usize;
            let remaining_chunks = target_chunks - actual_chunks;
            if remaining_chunks > 1 {
                let target = (actual_chunks + 1) * total_work / target_chunks;
                let remaining_pairs = pair_count - (idx + 1);
                if acc >= target && remaining_pairs >= remaining_chunks - 1 {
                    bounds[actual_chunks] = (start, idx + 1);
                    actual_chunks += 1;
                    start = idx + 1;
                }
            }
        }
        if start < pair_count {
            bounds[actual_chunks] = (start, pair_count);
            actual_chunks += 1;
        }
        if actual_chunks < 2 {
            return false;
        }
        if self.narrow.chunks.len() < actual_chunks {
            self.narrow.chunks.resize_with(actual_chunks, NarrowChunk::default);
        }
        let bodies_ref: &Bodies = bodies;
        let mut work: [Option<NarrowWork<'_>>; parallel::MAX_CHUNKS] = [const { None }; parallel::MAX_CHUNKS];
        let mut rest_pairs = contacts.current.as_mut_slice();
        for (slot, (&(s, e), chunk)) in work[..actual_chunks].iter_mut().zip(bounds[..actual_chunks].iter().zip(self.narrow.chunks[..actual_chunks].iter_mut())) {
            let (head, tail) = rest_pairs.split_at_mut(e - s);
            rest_pairs = tail;
            *slot = Some((s, head, chunk));
        }
        parallel::par_for_each_mut(&mut work[..actual_chunks], plan.workers, |_, item| {
            let (base_index, slice, chunk) = item.as_mut().expect("initialized narrowphase chunk");
            let base = *base_index;
            chunk.pairs.clear();
            chunk.pair_save.clear();
            chunk.points.clear();
            chunk.pos_pairs.clear();
            chunk.pos_points.clear();
            chunk.hits.clear();
            let mut manifold = Manifold::default();
            let mut out = ContactOut {
                pairs: &mut chunk.pairs,
                pair_save: &mut chunk.pair_save,
                points: &mut chunk.points,
                pos_pairs: &mut chunk.pos_pairs,
                pos_points: &mut chunk.pos_points,
            };
            for (offset, (pair, cache)) in slice.iter_mut().enumerate() {
                if let Some(hit) = collide_pair(bodies_ref, base + offset, *pair, cache, step, &mut manifold, &mut out) {
                    chunk.hits.push(hit);
                }
            }
        });
        for chunk in &mut self.narrow.chunks[..actual_chunks] {
            for hit in &chunk.hits { hit.apply(bodies, islands, &mut self.spheres, &mut self.patches); }
            let base_pt = self.equations.points.len() as u32;
            self.equations.pairs.extend(chunk.pairs.drain(..).map(|mut p| { p.point_start += base_pt; p }));
            self.equations.pair_save.append(&mut chunk.pair_save);
            self.equations.points.append(&mut chunk.points);

            self.equations.pos_pairs.append(&mut chunk.pos_pairs);
            self.equations.pos_points.append(&mut chunk.pos_points);
        }
        if crate::testing::on() { self.narrow.last_chunks = actual_chunks; }
        true
    }

    /// Guarded per-body register solver for uncoupled 1-dynamic-body external rows (e.g. walking
    /// crowds with zero contacts). Each dynamic body solves its contiguous rows in registers and
    /// stops repeating sweeps once impulses reach a bitwise fixed point. Returns `false` if any
    /// row couples two dynamic bodies or a body's rows are non-contiguous.
    fn solve_uncoupled_external(&mut self, bodies: &mut Bodies, rows: &mut [Row], tick: Substep) -> bool {
        let body_count = bodies.pos.len();
        if self.body_stamp.len() < body_count {
            self.body_stamp.resize(body_count, 0);
        }
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.body_stamp.fill(0);
            self.stamp = 1;
        }
        let stamp = self.stamp;
        let mut last_body = usize::MAX;
        for row in rows.iter() {
            let [a, b] = row.bodies;
            if !row.valid() || row.compliance != 0.0 || !bodies.live(a) || !bodies.live(b) { return false; }
            if row.magnitude_axes != 1 || row.position_target.is_some() || (row.min_impulse == f32::NEG_INFINITY && row.max_impulse == f32::INFINITY) { return false; }
            if tick.pair(bodies, [a, b]).is_none() { return false; }
            if bodies.meta[a].world != bodies.meta[b].world || bodies.meta[a].held || bodies.meta[b].held
                || !bodies.meta[a].prepared && !bodies.meta[b].prepared
                || (bodies.inv_mass[a] == 0.0 && bodies.inv_mass[b] == 0.0)
            {
                continue;
            }
            let dyn_a = bodies.inv_mass[a] > 0.0;
            let dyn_b = bodies.inv_mass[b] > 0.0;
            if a != b && dyn_a && dyn_b {
                return false;
            }
            if !(row.jacobian[0].linear.is_finite()
                && row.jacobian[0].angular.is_finite()
                && row.jacobian[1].linear.is_finite()
                && row.jacobian[1].angular.is_finite())
            {
                return false;
            }
            let d = if dyn_a { a } else { b };
            if d != last_body {
                if self.body_stamp[d] == stamp {
                    return false;
                }
                self.body_stamp[d] = stamp;
                last_body = d;
            }
        }

        #[cfg(debug_assertions)]
        let debug_oracle = (rows.to_vec(), bodies.velocity.linear.clone(), bodies.velocity.spin.clone());

        let mut cursor = 0usize;
        while cursor < rows.len() {
            let [a, b] = rows[cursor].bodies;
            if bodies.meta[a].world != bodies.meta[b].world || bodies.meta[a].held || bodies.meta[b].held
                || !bodies.meta[a].prepared && !bodies.meta[b].prepared
                || (bodies.inv_mass[a] == 0.0 && bodies.inv_mass[b] == 0.0)
            {
                rows[cursor].impulse = 0.0;
                cursor += 1;
                continue;
            }
            let d = if bodies.inv_mass[a] > 0.0 { a } else { b };
            let inv_m = bodies.inv_mass[d];
            let inv_i = bodies.inv_inertia[d];
            let mut vl = bodies.velocity.linear[d];
            let mut va = bodies.velocity.spin[d];
            self.single_eqs.clear();

            while cursor < rows.len() {
                let row = &mut rows[cursor];
                let [ra, rb] = row.bodies;
                if bodies.meta[ra].world != bodies.meta[rb].world || bodies.meta[ra].held || bodies.meta[rb].held
                    || !bodies.meta[ra].prepared && !bodies.meta[rb].prepared
                    || (bodies.inv_mass[ra] == 0.0 && bodies.inv_mass[rb] == 0.0)
                {
                    row.impulse = 0.0;
                    cursor += 1;
                    continue;
                }
                let rd = if bodies.inv_mass[ra] > 0.0 { ra } else { rb };
                if rd != d {
                    break;
                }
                bodies.meta[ra].constrained = true;
                bodies.meta[rb].constrained = true;
                let (jl, ja, static_lin, static_ang, static_mode) = if ra == rb {
                    let [first, second] = row.jacobian;
                    (first.linear + second.linear, first.angular + second.angular, 0.0, 0.0, 0u8)
                } else if rd == ra {
                    let s_vel = bodies.velocity.linear[rb];
                    let s_spin = bodies.velocity.spin[rb];
                    if s_vel == Vec3::ZERO && s_spin == Vec3::ZERO {
                        (row.jacobian[0].linear, row.jacobian[0].angular, 0.0, 0.0, 0u8)
                    } else {
                        (row.jacobian[0].linear, row.jacobian[0].angular,
                            row.jacobian[1].linear.dot(s_vel), row.jacobian[1].angular.dot(s_spin), 2u8)
                    }
                } else {
                    let s_vel = bodies.velocity.linear[ra];
                    let s_spin = bodies.velocity.spin[ra];
                    if s_vel == Vec3::ZERO && s_spin == Vec3::ZERO {
                        (row.jacobian[1].linear, row.jacobian[1].angular, 0.0, 0.0, 0u8)
                    } else {
                        (row.jacobian[1].linear, row.jacobian[1].angular,
                            row.jacobian[0].linear.dot(s_vel), row.jacobian[0].angular.dot(s_spin), 1u8)
                    }
                };
                let rl = jl * inv_m;
                let ra_vec = inv_i * ja;
                let denom = jl.dot(rl) + ja.dot(ra_vec);
                let mass = if denom > 0.0 { denom.recip() } else { 0.0 };
                let imp = row.impulse;
                if imp != 0.0 && mass != 0.0 {
                    vl += rl * imp;
                    va += ra_vec * imp;
                }
                self.single_eqs.push(SingleEq {
                    row_index: cursor,
                    jl,
                    ja,
                    rl,
                    ra: ra_vec,
                    target: row.target,
                    min_impulse: row.min_impulse,
                    max_impulse: row.max_impulse,
                    mass,
                    impulse: imp,
                    static_lin,
                    static_ang,
                    static_mode,
                });
                cursor += 1;
            }

            for _ in 0..SWEEPS {
                let mut changed = false;
                for eq in &mut self.single_eqs {
                    let speed = match eq.static_mode {
                        0 => eq.jl.dot(vl) + eq.ja.dot(va),
                        1 => ((eq.static_lin + eq.static_ang) + eq.jl.dot(vl)) + eq.ja.dot(va),
                        _ => ((eq.jl.dot(vl) + eq.ja.dot(va)) + eq.static_lin) + eq.static_ang,
                    };
                    let old = eq.impulse;
                    let next = (old + (eq.target - speed) * eq.mass).clamp(eq.min_impulse, eq.max_impulse);
                    let delta = next - old;
                    if !delta.is_finite() { continue; }
                    eq.impulse = next;
                    if delta != 0.0 && eq.mass != 0.0 {
                        vl += eq.rl * delta;
                        va += eq.ra * delta;
                    }
                    if next.to_bits() != old.to_bits() {
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }

            bodies.velocity.linear[d] = vl;
            bodies.velocity.spin[d] = va;
            for eq in &self.single_eqs {
                rows[eq.row_index].impulse = eq.impulse;
            }
        }

        #[cfg(debug_assertions)]
        {
            let (mut ref_rows, ref_lin, ref_spin) = debug_oracle;
            let mut ref_vel = Velocities { linear: ref_lin, spin: ref_spin };
            let mut ref_eqs = Vec::new();
            for (index, row) in ref_rows.iter_mut().enumerate() {
                let [a, b] = row.bodies;
                if bodies.meta[a].world != bodies.meta[b].world || bodies.meta[a].held || bodies.meta[b].held
                    || !bodies.meta[a].prepared && !bodies.meta[b].prepared
                    || (bodies.inv_mass[a] == 0.0 && bodies.inv_mass[b] == 0.0)
                {
                    row.impulse = 0.0;
                    continue;
                }
                let mut constraint = *row;
                if a == b {
                    let [first, second] = constraint.jacobian;
                    constraint.jacobian = [Jacobian { linear: first.linear + second.linear, angular: first.angular + second.angular }, Jacobian::default()];
                }
                let response: [Jacobian; 2] = std::array::from_fn(|k| {
                    let id = constraint.bodies[k];
                    Jacobian { linear: constraint.jacobian[k].linear * bodies.inv_mass[id], angular: bodies.inv_inertia[id] * constraint.jacobian[k].angular }
                });
                let mut denominator = 0.0;
                for (j, r) in constraint.jacobian.iter().zip(&response) {
                    denominator += j.linear.dot(r.linear) + j.angular.dot(r.angular);
                }
                let mass = if denominator > 0.0 { denominator.recip() } else { 0.0 };
                ref_eqs.push((index, constraint, response, mass));
            }
            for (_, c, r, mass) in &ref_eqs {
                let [a, b] = c.bodies;
                let d = c.impulse;
                if d != 0.0 && *mass != 0.0 {
                    ref_vel.linear[a] += r[0].linear * d;
                    ref_vel.spin[a] += r[0].angular * d;
                    ref_vel.linear[b] += r[1].linear * d;
                    ref_vel.spin[b] += r[1].angular * d;
                }
            }
            for _ in 0..SWEEPS {
                for (_, c, r, mass) in &mut ref_eqs {
                    let [a, b] = c.bodies;
                    let [ja, jb] = &c.jacobian;
                    let speed = ja.linear.dot(ref_vel.linear[a]) + ja.angular.dot(ref_vel.spin[a])
                        + jb.linear.dot(ref_vel.linear[b]) + jb.angular.dot(ref_vel.spin[b]);
                    let next = (c.impulse + (c.target - speed) * *mass).clamp(c.min_impulse, c.max_impulse);
                    let d = next - c.impulse;
                    if !d.is_finite() { continue; }
                    c.impulse = next;
                    if d != 0.0 && *mass != 0.0 {
                        ref_vel.linear[a] += r[0].linear * d;
                        ref_vel.spin[a] += r[0].angular * d;
                        ref_vel.linear[b] += r[1].linear * d;
                        ref_vel.spin[b] += r[1].angular * d;
                    }
                }
            }
            for (index, c, _, _) in &ref_eqs {
                ref_rows[*index].impulse = c.impulse;
            }
            for i in 0..bodies.pos.len() {
                assert_eq!(bodies.velocity.linear[i].to_array().map(f32::to_bits), ref_vel.linear[i].to_array().map(f32::to_bits), "uncoupled linear mismatch on body {i}");
                assert_eq!(bodies.velocity.spin[i].to_array().map(f32::to_bits), ref_vel.spin[i].to_array().map(f32::to_bits), "uncoupled spin mismatch on body {i}");
            }
            for (i, (got, want)) in rows.iter().zip(&ref_rows).enumerate() {
                assert_eq!(got.impulse.to_bits(), want.impulse.to_bits(), "uncoupled impulse mismatch on row {i}");
            }
        }

        true
    }
}

#[doc(hidden)]
fn sweep_scalar<const POSE: bool>(rows: &mut [(usize, ExternalEquation)], velocity: &mut Velocities,
    last: bool, versions: &mut Option<(&mut [u32], &mut u32)>) -> bool {
    let mut changed = false;
    for (_, equation) in rows {
        if last && equation.bilateral() { continue; }
        let (updated, wrote) = if POSE {
            let wrote = equation.solve_position(velocity);
            (wrote, wrote)
        } else { equation.solve(velocity) };
        changed |= updated;
        if wrote { invalidate_ends(equation, versions); }
    }
    changed
}

#[doc(hidden)]
pub fn sweep_external<const POSE: bool>(rows: &mut [(usize, ExternalEquation)], blocks: &[ImpulseBlock],
    velocity: &mut Velocities, last: bool, mut versions: Option<(&mut [u32], &mut u32)>) -> bool {
    if POSE || blocks.is_empty() { return sweep_scalar::<POSE>(rows, velocity, last, &mut versions); }
    let mut changed = false;
    let mut start = 0;
    for block in blocks {
        changed |= sweep_scalar::<false>(&mut rows[start..block.first], velocity, last, &mut versions);
        let end = block.first + block.width;
        let group = &mut rows[block.first..end];
        let mut impulse = Vec3::ZERO;
        let mut residual = Vec3::ZERO;
        for (i, (_, equation)) in group.iter().enumerate() {
            impulse[i] = equation.row.impulse;
            residual[i] = equation.residual(velocity);
        }
        let radius = group[0].1.row.max_impulse;
        let free = impulse + block.inverse * residual;
        let bounded = if free.length_squared() > radius * radius {
            // Derive every component from the same point velocity before projecting.
            // In offset-cube-limits the X-only request also delivers positive Y
            // momentum. Normalizing the free block impulse gives too much Y.
            let mut trial = impulse;
            for (i, (_, equation)) in group.iter().enumerate() {
                trial[i] += equation.mass * residual[i];
            }
            trial.clamp_length_max(radius)
        } else { free };
        for (i, (_, equation)) in group.iter_mut().enumerate() {
            let (updated, wrote) = equation.set(bounded[i], velocity);
            changed |= updated;
            if wrote { invalidate_ends(equation, &mut versions); }
        }
        start = end;
    }
    changed | sweep_scalar::<false>(&mut rows[start..], velocity, last, &mut versions)
}

impl Equations {
    fn acquire_symbols(&mut self, pool: &mut SymbolPool) { self.direct.acquire(pool, &self.external); }

    fn release_symbols(&mut self, pool: &mut SymbolPool) { self.direct.release(pool); }

    fn clear(&mut self) {
        self.pairs.clear();
        self.pair_save.clear();
        self.points.clear();
        self.pos_pairs.clear();
        self.pos_points.clear();
        self.external.clear();
        self.impulse_blocks.clear();
    }

    #[doc(hidden)]
    pub fn save(&self, contacts: &mut Contacts, rows: &mut [Row]) {
        for (index, equation) in &self.external { rows[*index].impulse = equation.row.impulse; }
        for (pair, save) in self.pairs.iter().zip(&self.pair_save) {
            let cache = &mut contacts.current[save.pair as usize].1;
            let s = pair.point_start as usize;
            let len = pair.len as usize;
            let t1 = pair.t1_inva.truncate();
            let t2 = pair.t2_invb.truncate();
            if let SavedFeatures::EqualShares(mask) = save.features {
                let pt = &self.points[s];
                let entries = &mut cache.points[..cache.len];
                let share = 1.0 / mask.count_ones() as f32;
                let tangent = (Vec3::ZERO + t1 * pt.t_impulse[0]) + t2 * pt.t_impulse[1];
                for (corner, entry) in entries.iter_mut().enumerate() {
                    let weight = if mask & (1 << corner) != 0 { share } else { 0.0 };
                    entry.normal = pt.n_impulse * weight;
                    entry.tangent = tangent * weight;
                }
            } else if let SavedFeatures::Consecutive(base) = save.features {
                for k in 0..len {
                    let pt = &self.points[s + k];
                    let entry = &mut cache.points[base as usize + k];
                    let tangent = (Vec3::ZERO + t1 * pt.t_impulse[0]) + t2 * pt.t_impulse[1];
                    entry.normal = pt.n_impulse;
                    entry.tangent = tangent;
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn prepare_versions(&mut self, n_bodies: usize) {
        if self.body_ver.len() < n_bodies {
            self.body_ver.resize(n_bodies, 0);
        }
        let max_bumps = ((self.pairs.len() + self.pos_pairs.len() + self.external.len() * 2) * (SWEEPS + POSITION_SWEEPS) + 64) as u32;
        if self.ver_counter >= (u32::MAX >> 1).saturating_sub(max_bumps) {
            self.body_ver.fill(0);
            self.ver_counter = 1;
        }
    }

    /// Solve velocity constraints directly on cache-resident 32-byte aligned `BodyVel` slices.
    fn solve_packed_vel(
        &mut self,
        vel: &mut [BodyVel],
        #[cfg(target_arch = "x86_64")] simd: simd_isa::Avx2Support,
    ) {
        for (_, equation) in &self.external { equation.apply_packed(equation.row.impulse, vel); }

        let use_vel_gate = if self.pairs.len() >= PAIR_GATE_THRESHOLD {
            if self.vel_skip_gate > 0 {
                self.vel_skip_gate -= 1;
                false
            } else {
                true
            }
        } else {
            self.vel_skip_gate = 0;
            false
        };
        if use_vel_gate {
            self.prepare_versions(vel.len());
        }

        if !self.pairs.is_empty() || !self.external.is_empty() {
            let mut gate_state = GateState {
                gates: &mut self.gates,
                body_ver: &mut self.body_ver,
                ver: &mut self.ver_counter,
            };
            let gate_arg = use_vel_gate.then_some(&mut gate_state);
            let kept_gate = {
                #[cfg(target_arch = "x86_64")]
                {
                    if simd.has_avx2() {
                        // Safety: `Avx2Support` can only hold `true` via `is_x86_feature_detected!("avx2")`.
                        unsafe {
                            simd_x86::avx2::solve_vel(&mut self.external, &self.impulse_blocks, &self.pairs, &mut self.points, vel, gate_arg)
                        }
                    } else {
                        // Safety: SSE2 is baseline on all `x86_64` targets.
                        unsafe {
                            simd_x86::sse2::solve_vel(&mut self.external, &self.impulse_blocks, &self.pairs, &mut self.points, vel, gate_arg)
                        }
                    }
                }
                #[cfg(not(target_arch = "x86_64"))]
                solve_vel_scalar(&mut self.external, &self.impulse_blocks, &self.pairs, &mut self.points, vel, gate_arg)
            };
            if use_vel_gate && !kept_gate {
                self.vel_skip_gate = 3;
            }
        }
    }

    /// Solve split position corrections directly on cache-resident 32-byte aligned `BodyVel` slices.
    fn solve_packed_pos(
        &mut self,
        corr: &mut [BodyVel],
        #[cfg(target_arch = "x86_64")] simd: simd_isa::Avx2Support,
    ) {
        let use_pos_gate = if self.pos_pairs.len() >= PAIR_GATE_THRESHOLD {
            if self.pos_skip_gate > 0 {
                self.pos_skip_gate -= 1;
                false
            } else {
                true
            }
        } else {
            self.pos_skip_gate = 0;
            false
        };
        if use_pos_gate {
            self.prepare_versions(corr.len());
        }

        // Split position impulses never contribute to published velocities or restitution.
        let has_ext_pos = self.external.iter().any(|(_, equation)| equation.row.position_target.is_some());
        if !self.pos_pairs.is_empty() || has_ext_pos {
            let mut gate_state = GateState {
                gates: &mut self.pos_gates,
                body_ver: &mut self.body_ver,
                ver: &mut self.ver_counter,
            };
            let gate_arg = use_pos_gate.then_some(&mut gate_state);
            let kept_gate = {
                #[cfg(target_arch = "x86_64")]
                {
                    if simd.has_avx2() {
                        // Safety: `Avx2Support` can only hold `true` via `is_x86_feature_detected!("avx2")`.
                        unsafe {
                            simd_x86::avx2::solve_pos(&mut self.external, &self.pos_pairs, &mut self.pos_points, corr, gate_arg)
                        }
                    } else {
                        // Safety: SSE2 is baseline on all `x86_64` targets.
                        unsafe {
                            simd_x86::sse2::solve_pos(&mut self.external, &self.pos_pairs, &mut self.pos_points, corr, gate_arg)
                        }
                    }
                }
                #[cfg(not(target_arch = "x86_64"))]
                solve_pos_scalar(&mut self.external, &self.pos_pairs, &mut self.pos_points, corr, gate_arg)
            };
            if use_pos_gate && !kept_gate {
                self.pos_skip_gate = 3;
            }
        }
    }

    #[doc(hidden)]
    pub fn solve(
        &mut self,
        velocity: &mut Velocities,
        correction: &mut Velocities,
        #[cfg(target_arch = "x86_64")] simd: simd_isa::Avx2Support,
    ) {
        if self.pairs.is_empty() && self.external.is_empty() && self.pos_pairs.is_empty() {
            return;
        }
        prepare_impulse_blocks(&self.external, &mut self.impulse_blocks);
        self.direct.factor(&mut self.external);
        let n_vel = velocity.linear.len();
        let n_corr = correction.linear.len();
        if self.vel_scratch.len() < n_vel {
            self.vel_scratch.resize(n_vel, BodyVel::default());
        }
        let dense_vel = (self.pairs.len() + self.external.len()) * 2 >= n_vel;
        if dense_vel {
            for i in 0..n_vel {
                self.vel_scratch[i] = BodyVel::from_vecs(velocity.linear[i], velocity.spin[i]);
            }
        } else {
            if self.touch_stamp.len() < n_vel {
                self.touch_stamp.resize(n_vel, 0);
            }
            self.touch_epoch = self.touch_epoch.wrapping_add(1);
            if self.touch_epoch == 0 {
                self.touch_stamp.fill(0);
                self.touch_epoch = 1;
            }
            let epoch = self.touch_epoch;
            self.touched.clear();
            let mut mark = |id: usize| {
                if self.touch_stamp[id] != epoch {
                    self.touch_stamp[id] = epoch;
                    self.touched.push(id as u32);
                    self.vel_scratch[id] = BodyVel::from_vecs(velocity.linear[id], velocity.spin[id]);
                }
            };
            for (_, eq) in &self.external {
                mark(eq.row.bodies[0]);
                mark(eq.row.bodies[1]);
            }
            for pair in &self.pairs {
                mark(pair.a as usize);
                mark(pair.b as usize);
            }
        }

        let mut vel_buf = std::mem::take(&mut self.vel_scratch);
        self.solve_packed_vel(
            &mut vel_buf[..n_vel],
            #[cfg(target_arch = "x86_64")]
            simd,
        );
        if dense_vel {
            for ((dst_l, dst_s), src) in velocity.linear.iter_mut().zip(&mut velocity.spin).zip(&vel_buf[..n_vel]) {
                *dst_l = src.lin.truncate();
                *dst_s = src.spin.truncate();
            }
        } else {
            for &id in &self.touched {
                let i = id as usize;
                velocity.linear[i] = vel_buf[i].lin.truncate();
                velocity.spin[i] = vel_buf[i].spin.truncate();
            }
        }
        self.vel_scratch = vel_buf;
        self.direct.solve(&mut self.external, velocity, false);

        let has_ext_pos = self.external.iter().any(|(_, equation)| equation.row.position_target.is_some());
        let has_pos = !self.pos_pairs.is_empty() || has_ext_pos;
        if has_pos {
            let pos_count = self.pos_pairs.len() + if has_ext_pos { self.external.len() } else { 0 };
            let dense_pos = pos_count * 2 >= n_corr;
            if self.corr_scratch.len() < n_corr {
                self.corr_scratch.resize(n_corr, BodyVel::default());
            }
            if dense_pos {
                for i in 0..n_corr {
                    self.corr_scratch[i] = BodyVel::from_vecs(correction.linear[i], correction.spin[i]);
                }
            } else {
                if self.touch_stamp.len() < n_corr {
                    self.touch_stamp.resize(n_corr, 0);
                }
                self.touch_epoch = self.touch_epoch.wrapping_add(1);
                if self.touch_epoch == 0 {
                    self.touch_stamp.fill(0);
                    self.touch_epoch = 1;
                }
                let epoch = self.touch_epoch;
                self.touched.clear();
                let mut mark = |id: usize| {
                    if self.touch_stamp[id] != epoch {
                        self.touch_stamp[id] = epoch;
                        self.touched.push(id as u32);
                        self.corr_scratch[id] = BodyVel::from_vecs(correction.linear[id], correction.spin[id]);
                    }
                };
                if has_ext_pos {
                    for (_, eq) in &self.external {
                        if eq.row.position_target.is_some() {
                            mark(eq.row.bodies[0]);
                            mark(eq.row.bodies[1]);
                        }
                    }
                }
                for pair in &self.pos_pairs {
                    mark(pair.a as usize);
                    mark(pair.b as usize);
                }
            }

            let mut corr_buf = std::mem::take(&mut self.corr_scratch);
            self.solve_packed_pos(
                &mut corr_buf[..n_corr],
                #[cfg(target_arch = "x86_64")]
                simd,
            );
            if dense_pos {
                for ((dst_l, dst_s), src) in correction.linear.iter_mut().zip(&mut correction.spin).zip(&corr_buf[..n_corr]) {
                    *dst_l = src.lin.truncate();
                    *dst_s = src.spin.truncate();
                }
            } else {
                for &id in &self.touched {
                    let i = id as usize;
                    correction.linear[i] = corr_buf[i].lin.truncate();
                    correction.spin[i] = corr_buf[i].spin.truncate();
                }
            }
            self.corr_scratch = corr_buf;
        }
        self.direct.solve(&mut self.external, correction, true);
        self.direct.finish_pose(&self.external, velocity, correction);
    }
}

// Keep small scenes and single-dominant-island piles on the calling thread. Each independent batch
// keeps its own dense aligned velocities and generation-stamped remap table so gather and solve
// both run in parallel with zero false sharing while preserving exact row order within every island.
#[derive(Default)]
struct Batch {
    equations: Equations,
    global: Vec<usize>,
    local: Vec<(u32, u32)>,
    stamp: u32,
    vel: Vec<BodyVel>,
    corr: Vec<BodyVel>,
    direct_vel: Velocities,
    direct_corr: Velocities,
}

impl Batch {
    fn gather(&mut self, bodies: &Bodies) {
        if self.local.len() < bodies.pos.len() {
            self.local.resize(bodies.pos.len(), (0, 0));
        }
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.local.fill((0, 0));
            self.stamp = 1;
        }
        let stamp = self.stamp;
        self.global.clear();
        let mut resolve = |body: usize| {
            let entry = &mut self.local[body];
            if entry.0 != stamp {
                let slot = self.global.len();
                *entry = (stamp, slot as u32);
                self.global.push(body);
                slot
            } else {
                entry.1 as usize
            }
        };
        for (_, equation) in &mut self.equations.external {
            equation.row.bodies = equation.row.bodies.map(&mut resolve);
        }
        for pair in &mut self.equations.pairs {
            pair.a = resolve(pair.a as usize) as u32;
            pair.b = resolve(pair.b as usize) as u32;
        }
        for pair in &mut self.equations.pos_pairs {
            pair.a = resolve(pair.a as usize) as u32;
            pair.b = resolve(pair.b as usize) as u32;
        }
        self.vel.clear();
        self.corr.clear();
        self.vel.reserve(self.global.len());
        self.corr.reserve(self.global.len());
        for &global in &self.global {
            self.vel.push(BodyVel::from_vecs(bodies.velocity.linear[global], bodies.velocity.spin[global]));
            self.corr.push(BodyVel::from_vecs(bodies.correction.linear[global], bodies.correction.spin[global]));
        }
    }

    fn solve(&mut self, #[cfg(target_arch = "x86_64")] simd: simd_isa::Avx2Support) {
        prepare_impulse_blocks(&self.equations.external, &mut self.equations.impulse_blocks);
        self.equations.direct.factor(&mut self.equations.external);
        self.equations.solve_packed_vel(
            &mut self.vel,
            #[cfg(target_arch = "x86_64")]
            simd,
        );
        if !self.equations.external.is_empty() {
            self.direct_vel.linear.clear();
            self.direct_vel.spin.clear();
            self.direct_vel.linear.reserve(self.vel.len());
            self.direct_vel.spin.reserve(self.vel.len());
            for v in &self.vel {
                self.direct_vel.linear.push(v.lin.truncate());
                self.direct_vel.spin.push(v.spin.truncate());
            }
            self.equations.direct.solve(&mut self.equations.external, &mut self.direct_vel, false);
            for (dst, (l, s)) in self.vel.iter_mut().zip(self.direct_vel.linear.iter().zip(&self.direct_vel.spin)) {
                *dst = BodyVel::from_vecs(*l, *s);
            }
        }
        self.equations.solve_packed_pos(
            &mut self.corr,
            #[cfg(target_arch = "x86_64")]
            simd,
        );
        if !self.equations.external.is_empty() {
            self.direct_corr.linear.clear();
            self.direct_corr.spin.clear();
            self.direct_corr.linear.reserve(self.corr.len());
            self.direct_corr.spin.reserve(self.corr.len());
            for v in &self.corr {
                self.direct_corr.linear.push(v.lin.truncate());
                self.direct_corr.spin.push(v.spin.truncate());
            }
            self.equations.direct.solve(&mut self.equations.external, &mut self.direct_corr, true);
            self.equations.direct.finish_pose(&self.equations.external, &self.direct_vel, &mut self.direct_corr);
            for (dst, (l, s)) in self.corr.iter_mut().zip(self.direct_corr.linear.iter().zip(&self.direct_corr.spin)) {
                *dst = BodyVel::from_vecs(*l, *s);
            }
        }
    }

    fn scatter(&self, bodies: &mut Bodies) {
        for (local, &global) in self.global.iter().enumerate() {
            if bodies.inv_mass[global] == 0.0 { continue; }
            bodies.velocity.linear[global] = self.vel[local].lin.truncate();
            bodies.velocity.spin[global] = self.vel[local].spin.truncate();
            bodies.correction.linear[global] = self.corr[local].lin.truncate();
            bodies.correction.spin[global] = self.corr[local].spin.truncate();
        }
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Parallel {
    work: Vec<usize>,
    roots: Vec<usize>,
    assigned: Vec<usize>,
    load: Vec<usize>,
    batches: Vec<Batch>,
    #[doc(hidden)]
    pub last_batches: usize,
}

// A direct pass visits each equality in forward and backward substitution.
// Count those traversals for each solve alongside the projected sweeps.
const fn external_work(bilateral: bool, pose: bool) -> usize {
    let substitutions = 2 * bilateral as usize * (1 + pose as usize);
    parallel::SOLVER_EXT_ROW_WORK + POSITION_SWEEPS * pose as usize + substitutions
}

impl Parallel {
    #[inline(never)]
    fn solve(
        &mut self,
        bodies: &mut Bodies,
        islands: &mut Islands,
        equations: &mut Equations,
        contacts: &mut Contacts,
        rows: &mut [Row],
        symbols: &mut SymbolPool,
    ) -> bool {
        self.last_batches = 0;
        let upper_work = equations.points.len() * parallel::SOLVER_CONTACT_ROW_WORK
            + equations.pos_points.len() * parallel::SOLVER_CONTACT_BIAS_WORK
            + equations.external.len() * external_work(true, true);
        if upper_work < parallel::SOLVER_MIN_TOTAL_WORK { return false; }
        let max_workers = parallel::active_workers();
        if max_workers < 2 { return false; }

        self.work.resize(bodies.pos.len(), 0);
        self.roots.clear();
        let mut total_work = 0usize;
        let mut largest_work = 0usize;
        let mut root = |[a, b]: [usize; 2]| islands.root(if bodies.inv_mass[a] != 0.0 { a } else { b });
        for pair in &equations.pairs {
            let id = root([pair.a as usize, pair.b as usize]);
            if self.work[id] == 0 { self.roots.push(id); }
            let w = (pair.len as usize) * parallel::SOLVER_CONTACT_ROW_WORK;
            self.work[id] += w;
            total_work += w;
            if self.work[id] > largest_work { largest_work = self.work[id]; }
        }
        for pair in &equations.pos_pairs {
            let id = root([pair.a as usize, pair.b as usize]);
            if self.work[id] == 0 { self.roots.push(id); }
            let w = (pair.len as usize) * parallel::SOLVER_CONTACT_BIAS_WORK;
            self.work[id] += w;
            total_work += w;
            if self.work[id] > largest_work { largest_work = self.work[id]; }
        }
        for (_, equation) in &equations.external {
            let id = root(equation.row.bodies);
            if self.work[id] == 0 { self.roots.push(id); }
            let work = external_work(equation.bilateral(), equation.row.position_target.is_some());
            self.work[id] += work;
            total_work += work;
            if self.work[id] > largest_work { largest_work = self.work[id]; }
        }
        let plan = parallel::plan_solver(total_work, largest_work, self.roots.len(), max_workers);
        if plan.workers < 2 {
            for &id in &self.roots { self.work[id] = 0; }
            return false;
        }
        // Longest-processing-time-first balancing by work (not row count) with deterministic tie-break.
        self.roots.sort_unstable_by_key(|&id| (Reverse(self.work[id]), id));
        self.assigned.resize(bodies.pos.len(), 0);
        self.load.clear();
        self.load.resize(plan.batches, 0);
        for &id in &self.roots {
            let job = self.load.iter().enumerate().min_by_key(|(_, load)| **load).expect("at least two batches").0;
            self.load[job] += self.work[id];
            self.assigned[id] = job;
            self.work[id] = 0;
        }
        if self.batches.len() < plan.batches { self.batches.resize_with(plan.batches, Batch::default); }
        let batches = &mut self.batches[..plan.batches];
        for batch in &mut *batches {
            batch.equations.clear();
        }
        for (mut pair, save) in equations.pairs.drain(..).zip(equations.pair_save.drain(..)) {
            let batch = self.assigned[root([pair.a as usize, pair.b as usize])];
            let eqs = &mut batches[batch].equations;
            let src_start = pair.point_start as usize;
            let len = pair.len as usize;
            pair.point_start = eqs.points.len() as u32;
            eqs.points.extend_from_slice(&equations.points[src_start..src_start + len]);
            eqs.pairs.push(pair);
            eqs.pair_save.push(save);
        }
        equations.points.clear();
        let mut pos_cursor = 0usize;
        for pair in equations.pos_pairs.drain(..) {
            let batch = self.assigned[root([pair.a as usize, pair.b as usize])];
            let eqs = &mut batches[batch].equations;
            let len = pair.len as usize;
            eqs.pos_points.extend_from_slice(&equations.pos_points[pos_cursor..pos_cursor + len]);
            pos_cursor += len;
            eqs.pos_pairs.push(pair);
        }
        equations.pos_points.clear();
        for entry in equations.external.drain(..) {
            let batch = self.assigned[root(entry.1.row.bodies)];
            batches[batch].equations.external.push(entry);
        }
        // Lease each mechanism on the caller before workers remap body indices.
        for batch in &mut *batches { batch.equations.acquire_symbols(symbols); }
        let bodies_ref: &Bodies = bodies;
        #[cfg(target_arch = "x86_64")]
        let simd = simd_isa::Avx2Support::detect();
        parallel::par_for_each_mut(batches, plan.workers, |_, batch| {
            batch.gather(bodies_ref);
            batch.solve(
                #[cfg(target_arch = "x86_64")]
                simd,
            );
        });
        for batch in batches {
            batch.equations.release_symbols(symbols);
            batch.scatter(bodies);
            batch.equations.save(contacts, rows);
        }
        self.last_batches = plan.batches;
        true
    }
}
