//! Roblox's Next Generation Physics Solver (`Workspace.NextGenerationPhysicsSolver = Enabled`).
//!
//! Measured on Studio 0.749.0.7491426 with the pinned flag file bd28d8f7e943 from the engine's own solver trace
//! (`DFFlagDebugSimPrimalConvergenceLogging` and `...ObjectiveLogging`, which change no bit) and the
//! `tools/physics/scenarios/solver-probes` scenes; the tunables are the build's compiled values (`getfflag`).
//! Bodies, broadphase, narrowphase, events and publication are shared with the legacy solver. This module replaces the
//! island solve, the contact rate rule and the sleep rule.
//!
//! Each island step has two stages:
//! - the velocity stage minimises the backward-Euler objective `½ Σ m|v − ṽ|²` (ṽ = v₀ + g·dt) plus one augmented
//!   Lagrangian term per row, with `7·(240·dt)` dual iterations of one Newton step each and the rows linearised once
//!   at the start-of-step pose;
//! - the position stage moves poses, never velocities: one Newton step with `mass^0.3` weights toward each contact's
//!   `(depth − 0.05)·0.1` and each joint's error.
//!
//! The Newton systems are solved per body (one body), as a coupled pair (two) or by preconditioned conjugate residuals
//! over the whole island (three or more), as the trace names them.
mod linear;
#[cfg(test)]
mod tests;
mod trace;

use glam::{Mat3, Vec3};
use super::{Substep, body::{Bodies, BodyId}, collide::{collide, Manifold}, contact::Contacts, island::Islands, rows::Row,
    solver::{MARGIN, SLOP}};

/// `Workspace.NextGenerationPhysicsSolver = Default` selects the legacy solver until Roblox's rollout phase 2
/// (announcement, 2026-12-02: "Default = Disabled for now").
pub(super) const DEFAULT_IS_NEXTGEN: bool = false;

/// DebugSimPrimalDualIts: dual iterations per 1/240 s of step (the trace's budget is 7, 14, 28 at 240, 120, 60 Hz).
const DUAL_ITERATIONS: usize = 7;
/// DebugSimPrimalVelocityLinearIts and PositionLinearIts: the PCR cap per 1/240 s of step (never reached in the trace).
const LINEAR_ITERATIONS: usize = 30;
/// DebugSimPrimalToleranceInv 100 and DebugSimPrimalLinearSolveAbsTol 1000 (× 1e-6).
const LINEAR_RELATIVE: f64 = 0.01;
const LINEAR_ABSOLUTE: f64 = 0.001;
/// DebugSimPrimalPenalty: a contact's start penalty is `Penalty · F / 240²` per unit of velocity error, F the force it
/// carries (below), at least the point's effective mass (DebugSimPrimalPenaltyMin binds only at low gravity).
const PENALTY: f64 = 750.0;
/// DebugSimPrimalPenaltyScaling 250: a joint or mover row's penalty is `PenaltyScaling · μ̄`, μ̄ its block's scalar
/// effective mass (NEXTGEN-MEASURE §13; Penalty and gravity had no effect).
const JOINT_PENALTY: f64 = 250.0;
/// DebugSimPrimalCollisionVelStageMinComplianceE7 10010: contact compliance per unit of the point's inverse effective
/// mass. A body resting on a support then sinks at `c/(1+c) · g·dt` (0.003273 stud/s at 60 Hz, solver-probes/rest-creep).
const CONTACT_COMPLIANCE: f64 = 1.001e-3;
/// DebugSimPrimalCollisionPosStageMinComplianceE7 526316: the position stage's contact compliance.
const CONTACT_POSITION_COMPLIANCE: f64 = 0.0526316;
/// DebugSimPrimalVel/PosStageMinComplianceE7 1 in the flag file: joint compliance.
const JOINT_COMPLIANCE: f64 = 1e-7;
/// Penetration up to 0.05 stud is left alone; beyond it each step targets PrimalCollisionPenetrationResolutionDamping
/// 10 % of the excess (solver-probes/penetration, spec §5.4).
const ALLOWANCE: f64 = 0.05;
const RESOLUTION: f64 = 0.1;
/// The contact allowance's shrink per stud/s of slip and its floor (0.0025 stud of clearance).
const SLIDE_ALLOWANCE: f64 = 0.0026264;
const SLIDE_ALLOWANCE_FLOOR: f64 = -0.002472;
/// A joint's position error is corrected at most 0.3 stud per step (solver-probes/joint-offset).
const JOINT_STEP: f64 = 0.3;
/// Position-stage weights: `m^0.3` for translation (spec §5.4, measured from `inertial_term_after` for masses 0.8 to
/// 80, and the 8:1 and 100:1 joint splits). Rotation uses the same factor times the inertia per unit mass, scaled
/// by 20: that gives the face-down cube's measured compliance scale 1.1501 against the ball's 1 (inferred).
const POSITION_EXPONENT: f64 = 0.3;
const POSITION_ANGULAR: f64 = 20.0;
/// Restitution applies to start-of-step approaches of at least 1 stud/s (NEXTGEN-MEASURE §13: 0.995 gives no bounce,
/// 1.0 bounces by the rule).
const BOUNCE_FLOOR: f32 = 1.0;
/// The fine step: penalties are per 1/240 s².
const FINE: f64 = 240.0;
const FIXED: u32 = u32::MAX;
/// The rotation per step above which an island takes a finer rate (NEXTGEN-MEASURE §12.3: 0.7741 ± 0.0003 rad).
const ROTATION_STEP: f64 = 0.7741;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Normal,
    Tangent,
    TangentSecond,
    Bounded,
    /// An implicit force (`Row::force`): impulse −(alpha + k·(J v − target)) capped at `hi`, no multiplier.
    Force,
    /// A fixed impulse (`min_impulse == max_impulse`), applied as an external impulse.
    Prescribed,
}

#[derive(Clone, Copy)]
struct Eq {
    body: [u32; 2],
    local: [u32; 2],
    j: [[f64; 6]; 2],
    target: f64,
    lo: f64,
    hi: f64,
    alpha: f64,
    rho: f64,
    k: f64,
    mu: f64,
    kind: Kind,
    friction: f64,
    /// Mass the penalty is scaled by: the dynamic end's, the lighter of two (NEXTGEN-MEASURE round 2).
    mass: f64,
    /// Force the contact carried at the end of the previous step (the patent's lagged force), zero when new.
    lagged: f64,
    /// Position-stage displacement along the row, zero for none.
    shift: f64,
    angular: bool,
    joint: bool,
    /// The row source's owner and block, for joint penalty blocks.
    owner: Option<crate::InstanceId>,
    block: u16,
    /// PenaltyScaling of a joint block in the velocity and position stages (250 and 250, or 20 and 2 for a rope).
    scale: f64,
    position_scale: f64,
    /// A joint row with a position error (even zero): it stays in the position stage so its block keeps its shape.
    positional: bool,
    /// Inverse effective mass of the row's unsolved dynamic ends (a sleeping support), for contact compliance.
    boundary: f64,
    /// −1 for a row authored with bounds [−∞, 0], solved flipped as a one-sided row; its impulse is written back negated.
    sign: f64,
    write: Write,
    active: bool,
    p: f64,
    h: [f64; 3],
}

#[derive(Clone, Copy)]
enum Write { None, Point { pair: u32, point: u8, t1: Vec3, t2: Vec3 }, Row(u32) }

/// The island's Hessian as 6x6 blocks: one per body and one per pair of bodies a row couples.
/// `diag` blocks are stored column-major (`block[6 * c + r] = D[r, c]`) and `base_off_col` caches
/// column-major copies of `base_off` so unchanged iterations execute pure column-oriented SIMD with
/// zero horizontal sums while deviating iterations only clone/update single-layout `off` blocks.
#[derive(Default)]
struct Blocks {
    diag: Vec<[f64; 36]>,
    off: Vec<[f64; 36]>,
    /// The Hessian with every row at its nominal weight (contacts active and sticking, joints inside their bounds),
    /// built once per step: each Newton step adds only the rows whose weight differs from it.
    base_diag: Vec<[f64; 36]>,
    base_off: Vec<[f64; 36]>,
    base_off_col: Vec<[f64; 36]>,
    /// Inverse diagonal of `base_diag`, reused directly when no row deviates from its nominal weight.
    base_inv_diag: Vec<f64>,
    /// Whether the active Hessian lives in `diag`/`off` (true) or unchanged in `base_diag`/`base_off` (false).
    dirty: bool,
    pairs: Vec<(u32, u32)>,
    eq_block: Vec<u32>,
    keys: Vec<(u64, u32)>,
}

#[inline]
fn outer_col(block: &mut [f64; 36], weight: f64, a: &[f64; 6], b: &[f64; 6]) {
    for r in 0..6 {
        let x = weight * a[r];
        if x == 0.0 { continue; }
        block[r] += x * b[0];
        block[6 + r] += x * b[1];
        block[12 + r] += x * b[2];
        block[18 + r] += x * b[3];
        block[24 + r] += x * b[4];
        block[30 + r] += x * b[5];
    }
}

#[inline]
fn outer_row(block: &mut [f64; 36], weight: f64, a: &[f64; 6], b: &[f64; 6]) {
    for r in 0..6 {
        let x = weight * a[r];
        if x == 0.0 { continue; }
        let row = &mut block[6 * r..6 * r + 6];
        row[0] += x * b[0];
        row[1] += x * b[1];
        row[2] += x * b[2];
        row[3] += x * b[3];
        row[4] += x * b[4];
        row[5] += x * b[5];
    }
}

impl Blocks {
    /// The coupled pairs of the rows, fixed for the step.
    fn structure(&mut self, eqs: &[Eq]) {
        self.keys.clear();
        self.eq_block.clear();
        self.eq_block.resize(eqs.len(), FIXED);
        for (e, eq) in eqs.iter().enumerate() {
            let [a, b] = eq.local;
            if a != FIXED && b != FIXED && a != b {
                self.keys.push(((u64::from(a.min(b)) << 32) | u64::from(a.max(b)), e as u32));
            }
        }
        self.keys.sort_unstable();
        self.pairs.clear();
        let mut last = u64::MAX;
        for &(key, e) in &self.keys {
            if key != last {
                self.pairs.push(((key >> 32) as u32, key as u32));
                last = key;
            }
            self.eq_block[e as usize] = (self.pairs.len() - 1) as u32;
        }
        self.off.resize(self.pairs.len(), [0.0; 36]);
    }

    /// Add `weight · Jxᵀ Jy` of two rows sharing their ends into the blocks.
    fn add(&mut self, block: u32, x: &Eq, y: &Eq, weight: f64) {
        for side in 0..2 {
            let l = x.local[side];
            if l != FIXED { outer_col(&mut self.diag[l as usize], weight, &x.j[side], &y.j[side]); }
        }
        if block != FIXED {
            let (lo, hi) = if x.local[0] < x.local[1] { (0, 1) } else { (1, 0) };
            outer_row(&mut self.off[block as usize], weight, &x.j[lo], &y.j[hi]);
        }
    }

    /// The nominal weights of a row (or of a tangent pair, on its first row).
    fn nominal(eq: &Eq) -> [f64; 3] {
        match eq.kind {
            Kind::Tangent => [eq.k, 0.0, eq.k],
            Kind::TangentSecond => [0.0; 3],
            Kind::Normal | Kind::Bounded | Kind::Force => [eq.k, 0.0, 0.0],
            Kind::Prescribed => [0.0; 3],
        }
    }

    /// Build the nominal Hessian of the step's rows (their penalties are fixed for the step).
    fn prepare(&mut self, local: &Local, eqs: &[Eq], n: usize) {
        self.assemble_with(local, eqs, n, Self::nominal);
        std::mem::swap(&mut self.diag, &mut self.base_diag);
        std::mem::swap(&mut self.off, &mut self.base_off);
        self.base_off_col.resize(self.base_off.len(), [0.0; 36]);
        for (src, dst) in self.base_off.iter().zip(&mut self.base_off_col) {
            for r in 0..6 {
                for c in 0..6 {
                    dst[6 * c + r] = src[6 * r + c];
                }
            }
        }
        self.base_inv_diag.clear();
        self.base_inv_diag.reserve(6 * n);
        for l in 0..n {
            let block = &self.base_diag[l];
            for c in 0..6 {
                let d = block[c * 7];
                self.base_inv_diag.push(if d > 0.0 { 1.0 / d } else { 0.0 });
            }
        }
        self.dirty = false;
    }

    #[inline]
    fn active_diag(&self) -> &[[f64; 36]] {
        if self.dirty { &self.diag } else { &self.base_diag }
    }

    /// The Hessian at the rows' current weights: the nominal one plus each deviating row's difference.
    /// Avoids cloning `base_diag`/`base_off` completely when every row stays at its nominal weight.
    fn assemble(&mut self, _local: &Local, eqs: &[Eq], _n: usize) -> bool {
        let mut deviated = false;
        let mut e = 0;
        while e < eqs.len() {
            let eq = &eqs[e];
            let nominal = Self::nominal(eq);
            let h = [eq.h[0] - nominal[0], eq.h[1] - nominal[1], eq.h[2] - nominal[2]];
            if eq.kind == Kind::Tangent {
                if h != [0.0; 3] {
                    if !deviated {
                        self.diag.clone_from(&self.base_diag);
                        self.off.clone_from(&self.base_off);
                        deviated = true;
                    }
                    let (a, b) = (&eqs[e], &eqs[e + 1]);
                    let block = self.eq_block[e];
                    if h[0] != 0.0 { self.add(block, a, a, h[0]); }
                    if h[1] != 0.0 { self.add(block, a, b, h[1]); self.add(block, b, a, h[1]); }
                    if h[2] != 0.0 { self.add(block, b, b, h[2]); }
                }
                e += 2;
                continue;
            }
            if h[0] != 0.0 {
                if !deviated {
                    self.diag.clone_from(&self.base_diag);
                    self.off.clone_from(&self.base_off);
                    deviated = true;
                }
                self.add(self.eq_block[e], eq, eq, h[0]);
            }
            e += 1;
        }
        self.dirty = deviated;
        deviated
    }

    fn assemble_with(&mut self, local: &Local, eqs: &[Eq], n: usize, weight: impl Fn(&Eq) -> [f64; 3]) {
        self.diag.clear();
        for l in 0..n {
            let mut block = [0.0; 36];
            for c in 0..3 { block[7 * c] = local.m[l]; }
            let i = &local.inertia[l];
            for r in 0..3 { for c in 0..3 { block[6 * (3 + c) + 3 + r] = i[c * 3 + r]; } }
            self.diag.push(block);
        }
        for block in &mut self.off { *block = [0.0; 36]; }
        let mut e = 0;
        while e < eqs.len() {
            let eq = &eqs[e];
            if eq.kind == Kind::Tangent {
                let h = weight(eq);
                if h != [0.0; 3] {
                    let (a, b) = (&eqs[e], &eqs[e + 1]);
                    let block = self.eq_block[e];
                    self.add(block, a, a, h[0]);
                    if h[1] != 0.0 { self.add(block, a, b, h[1]); self.add(block, b, a, h[1]); }
                    self.add(block, b, b, h[2]);
                }
                e += 2;
                continue;
            }
            let h = weight(eq);
            if h[0] != 0.0 { self.add(self.eq_block[e], eq, eq, h[0]); }
            e += 1;
        }
    }

    fn product(&self, n: usize, x: &[f64], y: &mut [f64]) {
        let m = self.pairs.len();
        if !self.dirty {
            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2") {
                // Safety: AVX2 runtime detection succeeded; slice lengths match `n` and `m`.
                unsafe {
                    Self::product_avx2_dual(&self.base_diag[..n], &self.base_off[..m], &self.base_off_col[..m], &self.pairs, &x[..6 * n], &mut y[..6 * n]);
                }
                return;
            }
            Self::product_scalar_dual(&self.base_diag[..n], &self.base_off[..m], &self.base_off_col[..m], &self.pairs, &x[..6 * n], &mut y[..6 * n]);
            return;
        }
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // Safety: AVX2 runtime detection succeeded; slice lengths match `n` and `m`.
            unsafe {
                Self::product_avx2_row(&self.diag[..n], &self.off[..m], &self.pairs, &x[..6 * n], &mut y[..6 * n]);
            }
            return;
        }
        Self::product_scalar_row(&self.diag[..n], &self.off[..m], &self.pairs, &x[..6 * n], &mut y[..6 * n]);
    }

    fn product_scalar_dual(diag: &[[f64; 36]], off_row: &[[f64; 36]], off_col: &[[f64; 36]], pairs: &[(u32, u32)], x: &[f64], y: &mut [f64]) {
        for (l, block) in diag.iter().enumerate() {
            let base = 6 * l;
            let x0 = x[base];
            let mut s = [block[0] * x0, block[1] * x0, block[2] * x0, block[3] * x0, block[4] * x0, block[5] * x0];
            for c in 1..6 {
                let xc = x[base + c];
                let col = &block[6 * c..6 * c + 6];
                s[0] += col[0] * xc;
                s[1] += col[1] * xc;
                s[2] += col[2] * xc;
                s[3] += col[3] * xc;
                s[4] += col[4] * xc;
                s[5] += col[5] * xc;
            }
            y[base..base + 6].copy_from_slice(&s);
        }
        for ((&(lo, hi), row_major), col_major) in pairs.iter().zip(off_row).zip(off_col) {
            let (lo, hi) = (6 * lo as usize, 6 * hi as usize);
            let mut s_lo = [0.0f64; 6];
            let mut s_hi = [0.0f64; 6];
            for k in 0..6 {
                let xh = x[hi + k];
                let col = &col_major[6 * k..6 * k + 6];
                s_lo[0] += col[0] * xh;
                s_lo[1] += col[1] * xh;
                s_lo[2] += col[2] * xh;
                s_lo[3] += col[3] * xh;
                s_lo[4] += col[4] * xh;
                s_lo[5] += col[5] * xh;
                let xl = x[lo + k];
                let row = &row_major[6 * k..6 * k + 6];
                s_hi[0] += row[0] * xl;
                s_hi[1] += row[1] * xl;
                s_hi[2] += row[2] * xl;
                s_hi[3] += row[3] * xl;
                s_hi[4] += row[4] * xl;
                s_hi[5] += row[5] * xl;
            }
            for c in 0..6 {
                y[lo + c] += s_lo[c];
                y[hi + c] += s_hi[c];
            }
        }
    }

    fn product_scalar_row(diag: &[[f64; 36]], off: &[[f64; 36]], pairs: &[(u32, u32)], x: &[f64], y: &mut [f64]) {
        for (l, block) in diag.iter().enumerate() {
            let base = 6 * l;
            let x0 = x[base];
            let mut s = [block[0] * x0, block[1] * x0, block[2] * x0, block[3] * x0, block[4] * x0, block[5] * x0];
            for c in 1..6 {
                let xc = x[base + c];
                let col = &block[6 * c..6 * c + 6];
                s[0] += col[0] * xc;
                s[1] += col[1] * xc;
                s[2] += col[2] * xc;
                s[3] += col[3] * xc;
                s[4] += col[4] * xc;
                s[5] += col[5] * xc;
            }
            y[base..base + 6].copy_from_slice(&s);
        }
        for (&(lo, hi), block) in pairs.iter().zip(off) {
            let (lo, hi) = (6 * lo as usize, 6 * hi as usize);
            let x_lo: [f64; 6] = [x[lo], x[lo + 1], x[lo + 2], x[lo + 3], x[lo + 4], x[lo + 5]];
            let x_hi: [f64; 6] = [x[hi], x[hi + 1], x[hi + 2], x[hi + 3], x[hi + 4], x[hi + 5]];
            let mut s_lo = [0.0f64; 6];
            let mut s_hi = [0.0f64; 6];
            for r in 0..6 {
                let row = &block[6 * r..6 * r + 6];
                s_lo[r] = (((((row[0] * x_hi[0]) + row[1] * x_hi[1]) + row[2] * x_hi[2]) + row[3] * x_hi[3]) + row[4] * x_hi[4]) + row[5] * x_hi[5];
                let xr = x_lo[r];
                s_hi[0] += row[0] * xr;
                s_hi[1] += row[1] * xr;
                s_hi[2] += row[2] * xr;
                s_hi[3] += row[3] * xr;
                s_hi[4] += row[4] * xr;
                s_hi[5] += row[5] * xr;
            }
            for c in 0..6 {
                y[lo + c] += s_lo[c];
                y[hi + c] += s_hi[c];
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn product_avx2_dual(diag: &[[f64; 36]], off_row: &[[f64; 36]], off_col: &[[f64; 36]], pairs: &[(u32, u32)], x: &[f64], y: &mut [f64]) {
        use std::arch::x86_64::*;
        for (l, block) in diag.iter().enumerate() {
            let base = 6 * l;
            let xp = unsafe { x.as_ptr().add(base) };
            let bp = block.as_ptr();
            let x0 = unsafe { *xp };
            let mut y03 = unsafe { _mm256_mul_pd(_mm256_loadu_pd(bp), _mm256_set1_pd(x0)) };
            let mut y45 = unsafe { _mm_mul_pd(_mm_loadu_pd(bp.add(4)), _mm_set1_pd(x0)) };
            for c in 1..6 {
                let xc = unsafe { *xp.add(c) };
                let cp = unsafe { bp.add(6 * c) };
                y03 = _mm256_add_pd(y03, _mm256_mul_pd(unsafe { _mm256_loadu_pd(cp) }, _mm256_set1_pd(xc)));
                y45 = _mm_add_pd(y45, _mm_mul_pd(unsafe { _mm_loadu_pd(cp.add(4)) }, _mm_set1_pd(xc)));
            }
            unsafe {
                let yp = y.as_mut_ptr().add(base);
                _mm256_storeu_pd(yp, y03);
                _mm_storeu_pd(yp.add(4), y45);
            }
        }
        for ((&(lo, hi), row_major), col_major) in pairs.iter().zip(off_row).zip(off_col) {
            let (lo, hi) = (6 * lo as usize, 6 * hi as usize);
            let xlo_p = unsafe { x.as_ptr().add(lo) };
            let xhi_p = unsafe { x.as_ptr().add(hi) };
            let rp = row_major.as_ptr();
            let cp = col_major.as_ptr();
            let xh0 = unsafe { *xhi_p };
            let xl0 = unsafe { *xlo_p };
            let mut slo_03 = unsafe { _mm256_mul_pd(_mm256_loadu_pd(cp), _mm256_set1_pd(xh0)) };
            let mut slo_45 = unsafe { _mm_mul_pd(_mm_loadu_pd(cp.add(4)), _mm_set1_pd(xh0)) };
            let mut shi_03 = unsafe { _mm256_mul_pd(_mm256_loadu_pd(rp), _mm256_set1_pd(xl0)) };
            let mut shi_45 = unsafe { _mm_mul_pd(_mm_loadu_pd(rp.add(4)), _mm_set1_pd(xl0)) };
            for k in 1..6 {
                let xh = unsafe { *xhi_p.add(k) };
                let xl = unsafe { *xlo_p.add(k) };
                let ck = unsafe { cp.add(6 * k) };
                let rk = unsafe { rp.add(6 * k) };
                slo_03 = _mm256_add_pd(slo_03, _mm256_mul_pd(unsafe { _mm256_loadu_pd(ck) }, _mm256_set1_pd(xh)));
                slo_45 = _mm_add_pd(slo_45, _mm_mul_pd(unsafe { _mm_loadu_pd(ck.add(4)) }, _mm_set1_pd(xh)));
                shi_03 = _mm256_add_pd(shi_03, _mm256_mul_pd(unsafe { _mm256_loadu_pd(rk) }, _mm256_set1_pd(xl)));
                shi_45 = _mm_add_pd(shi_45, _mm_mul_pd(unsafe { _mm_loadu_pd(rk.add(4)) }, _mm_set1_pd(xl)));
            }
            unsafe {
                let ylo_p = y.as_mut_ptr().add(lo);
                _mm256_storeu_pd(ylo_p, _mm256_add_pd(_mm256_loadu_pd(ylo_p), slo_03));
                _mm_storeu_pd(ylo_p.add(4), _mm_add_pd(_mm_loadu_pd(ylo_p.add(4)), slo_45));
                let yhi_p = y.as_mut_ptr().add(hi);
                _mm256_storeu_pd(yhi_p, _mm256_add_pd(_mm256_loadu_pd(yhi_p), shi_03));
                _mm_storeu_pd(yhi_p.add(4), _mm_add_pd(_mm_loadu_pd(yhi_p.add(4)), shi_45));
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn product_avx2_row(diag: &[[f64; 36]], off: &[[f64; 36]], pairs: &[(u32, u32)], x: &[f64], y: &mut [f64]) {
        use std::arch::x86_64::*;
        #[inline]
        #[target_feature(enable = "avx2")]
        fn hsum6_exact(p03: __m256d, p45: __m128d) -> f64 {
            let lo128 = _mm256_castpd256_pd128(p03);
            let hi128 = _mm256_extractf128_pd::<1>(p03);
            let p0 = _mm_cvtsd_f64(lo128);
            let p1 = _mm_cvtsd_f64(_mm_unpackhi_pd(lo128, lo128));
            let p2 = _mm_cvtsd_f64(hi128);
            let p3 = _mm_cvtsd_f64(_mm_unpackhi_pd(hi128, hi128));
            let p4 = _mm_cvtsd_f64(p45);
            let p5 = _mm_cvtsd_f64(_mm_unpackhi_pd(p45, p45));
            ((((p0 + p1) + p2) + p3) + p4) + p5
        }
        for (l, block) in diag.iter().enumerate() {
            let base = 6 * l;
            let xp = unsafe { x.as_ptr().add(base) };
            let bp = block.as_ptr();
            let x0 = unsafe { *xp };
            let mut y03 = unsafe { _mm256_mul_pd(_mm256_loadu_pd(bp), _mm256_set1_pd(x0)) };
            let mut y45 = unsafe { _mm_mul_pd(_mm_loadu_pd(bp.add(4)), _mm_set1_pd(x0)) };
            for c in 1..6 {
                let xc = unsafe { *xp.add(c) };
                let cp = unsafe { bp.add(6 * c) };
                y03 = _mm256_add_pd(y03, _mm256_mul_pd(unsafe { _mm256_loadu_pd(cp) }, _mm256_set1_pd(xc)));
                y45 = _mm_add_pd(y45, _mm_mul_pd(unsafe { _mm_loadu_pd(cp.add(4)) }, _mm_set1_pd(xc)));
            }
            unsafe {
                let yp = y.as_mut_ptr().add(base);
                _mm256_storeu_pd(yp, y03);
                _mm_storeu_pd(yp.add(4), y45);
            }
        }
        for (&(lo, hi), block) in pairs.iter().zip(off) {
            let (lo, hi) = (6 * lo as usize, 6 * hi as usize);
            let xlo_p = unsafe { x.as_ptr().add(lo) };
            let xhi_p = unsafe { x.as_ptr().add(hi) };
            let xhi_03 = unsafe { _mm256_loadu_pd(xhi_p) };
            let xhi_45 = unsafe { _mm_loadu_pd(xhi_p.add(4)) };
            let mut shi_03 = _mm256_setzero_pd();
            let mut shi_45 = _mm_setzero_pd();
            let bp = block.as_ptr();
            let ylo_p = unsafe { y.as_mut_ptr().add(lo) };
            for r in 0..6 {
                let rp = unsafe { bp.add(6 * r) };
                let r03 = unsafe { _mm256_loadu_pd(rp) };
                let r45 = unsafe { _mm_loadu_pd(rp.add(4)) };
                let p03 = _mm256_mul_pd(r03, xhi_03);
                let p45 = _mm_mul_pd(r45, xhi_45);
                unsafe { *ylo_p.add(r) += hsum6_exact(p03, p45); }
                let xr = unsafe { *xlo_p.add(r) };
                shi_03 = _mm256_add_pd(shi_03, _mm256_mul_pd(r03, _mm256_set1_pd(xr)));
                shi_45 = _mm_add_pd(shi_45, _mm_mul_pd(r45, _mm_set1_pd(xr)));
            }
            unsafe {
                let yhi_p = y.as_mut_ptr().add(hi);
                _mm256_storeu_pd(yhi_p, _mm256_add_pd(_mm256_loadu_pd(yhi_p), shi_03));
                _mm_storeu_pd(yhi_p.add(4), _mm_add_pd(_mm_loadu_pd(yhi_p.add(4)), shi_45));
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Island { bodies: (u32, u32), eqs: (u32, u32), stride: usize }

#[derive(Default)]
struct Local {
    id: Vec<BodyId>,
    m: Vec<f64>,
    inv_m: Vec<f64>,
    inertia: Vec<[f64; 9]>,
    inv_inertia: Vec<[f64; 9]>,
    vt: Vec<[f64; 6]>,
    v: Vec<[f64; 6]>,
    v0: Vec<[f64; 6]>,
}

impl Local {
    fn clear(&mut self) {
        self.id.clear(); self.m.clear(); self.inv_m.clear(); self.inertia.clear(); self.inv_inertia.clear();
        self.vt.clear(); self.v.clear(); self.v0.clear();
    }
}

#[derive(Default)]
pub(super) struct NextGen {
    eqs: Vec<Eq>,
    sorted: Vec<Eq>,
    slot: Vec<u32>,
    parent: Vec<u32>,
    members: Vec<BodyId>,
    islands: Vec<Island>,
    order: Vec<u32>,
    member_island: Vec<u32>,
    member_local: Vec<u32>,
    sorted_members: Vec<BodyId>,
    counts: Vec<u32>,
    local: Local,
    pos_weights: Local,
    pos_rows: Vec<Eq>,
    pos_out: Vec<[f64; 6]>,
    grad: Vec<f64>,
    delta: Vec<f64>,
    dense: Vec<f64>,
    diag: Vec<f64>,
    pcr: linear::Pcr,
    blocks: Blocks,
    pub frame: u64,
    /// The world's creation phase (REE_PHYSICS_WORLD_PHASE), recorded in the trace.
    pub world_phase: u8,
    /// Bodies whose velocity or CFrame a script wrote since the last step.
    pub written: Vec<BodyId>,
    solves: u64,
    trace: Option<trace::Trace>,
}

fn mat(m: Mat3) -> [f64; 9] {
    let c = m.to_cols_array();
    std::array::from_fn(|i| f64::from(c[i]))
}

#[inline]
fn mul3(m: &[f64; 9], v: [f64; 3]) -> [f64; 3] {
    // Column-major, as glam stores it.
    [m[0] * v[0] + m[3] * v[1] + m[6] * v[2], m[1] * v[0] + m[4] * v[1] + m[7] * v[2], m[2] * v[0] + m[5] * v[1] + m[8] * v[2]]
}

#[inline]
fn row6(linear: Vec3, angular: Vec3) -> [f64; 6] {
    [linear.x, linear.y, linear.z, angular.x, angular.y, angular.z].map(f64::from)
}

#[inline(always)]
fn dot6(a: &[f64; 6], b: &[f64; 6]) -> f64 {
    (((((a[0] * b[0]) + a[1] * b[1]) + a[2] * b[2]) + a[3] * b[3]) + a[4] * b[4]) + a[5] * b[5]
}

impl NextGen {
    pub fn new() -> Self {
        Self { trace: trace::Trace::from_environment(), ..Self::default() }
    }

    fn stepping(bodies: &Bodies, id: BodyId, tick: Substep) -> bool {
        let m = &bodies.meta[id];
        bodies.inv_mass[id] > 0.0 && m.prepared && !m.held && tick.duration(m.clock()).is_some()
    }

    /// The velocity of an end that is not solved in this step: an anchored part's prescribed velocity, and for a
    /// sleeping body or one on another clock its retained velocity (SLEEP, s06/stack5: the awake top box keeps sliding
    /// at twice the floor creep relative to the sleeping one below it).
    fn fixed_velocity(bodies: &Bodies, id: BodyId, offset: Vec3) -> Vec3 {
        bodies.velocity.linear[id] + bodies.velocity.spin[id].cross(offset)
    }

    /// The inverse effective mass a boundary body would add to a row along `axis` at `offset`, for contact compliance
    /// (SLEEP: a sleeping support still counts its mass in the contact's compliance).
    fn boundary_inverse_mass(bodies: &Bodies, id: BodyId, offset: Vec3, axis: Vec3) -> f64 {
        if bodies.inv_mass[id] == 0.0 { return 0.0; }
        let r = offset.cross(axis);
        f64::from(bodies.inv_mass[id] + r.dot(bodies.inv_inertia[id] * r))
    }

    /// The velocity at the start of the step, before gravity, of a point on a solved body.
    fn start_velocity(bodies: &Bodies, id: BodyId, offset: Vec3, gravity: Vec3, dt: f32) -> Vec3 {
        let (linear, spin) = if bodies.meta[id].pair_epoch == bodies.pair_epoch {
            (bodies.before_contact_forces.linear[id], bodies.before_contact_forces.spin[id])
        } else { (bodies.velocity.linear[id] - gravity * dt, bodies.velocity.spin[id]) };
        linear + spin.cross(offset)
    }

    pub fn step(&mut self, bodies: &mut Bodies, contacts: &mut Contacts, islands: &mut Islands, rows: &mut [Row], tick: Substep) {
        self.eqs.clear();
        let gravity = tick.gravity;
        let mut manifold = Manifold::default();
        for (pair_index, (pair, cache)) in contacts.current.iter_mut().enumerate() {
            let (a, b) = (&bodies.shapes[pair.0], &bodies.shapes[pair.1]);
            let (i, j) = (a.body, b.body);
            let Some((_, dt)) = tick.pair(bodies, [i, j]) else { continue };
            if !collide(&a.shape, &a.pose, &b.shape, &b.pose, MARGIN, &mut manifold) || !manifold.normal.is_finite() || manifold.len == 0
                || manifold.points[..manifold.len as usize].iter().any(|p| !p.pos.is_finite() || !p.depth.is_finite()) {
                cache.len = 0;
                continue;
            }
            // A box created exactly touching another gets its contact one 240 Hz tick late; a ball's comes at once
            // (NEXTGEN-MEASURE round 2; solver-probes/rest-creep frame 1: the boxes fell 0.0034 stud, the ball crept).
            if cache.len == 0 && matches!((&a.shape, &b.shape), (super::collide::Shape::Box { .. }, super::collide::Shape::Box { .. }))
                && manifold.points[..manifold.len as usize].iter().all(|p| p.depth <= 1e-4) {
                continue;
            }
            cache.refresh(&manifold, &a.pose, &b.pose, SLOP);
            let (friction, elasticity) = a.material.combine(b.material);
            let ends = [i, j];
            let solved = ends.map(|id| Self::stepping(bodies, id, tick));
            if !solved[0] && !solved[1] { continue; }
            let normal = manifold.normal;
            let t1 = normal.any_orthonormal_vector();
            let t2 = normal.cross(t1);
            let mass = Self::reference_mass(bodies, ends, solved);
            for (point, p) in manifold.points[..cache.len].iter().enumerate() {
                let offsets = [p.pos - bodies.pos[i], p.pos - bodies.pos[j]];
                let start = |side: usize| if solved[side] { Self::start_velocity(bodies, ends[side], offsets[side], gravity, dt) }
                    else { Self::fixed_velocity(bodies, ends[side], offsets[side]) };
                let approach = normal.dot(start(1) - start(0));
                // Restitution targets e·|v_n| of the approaching start velocity (solver-probes/bounce, to 4e-6 stud/s).
                let bounce = if approach <= -BOUNCE_FLOOR { -f64::from(elasticity) * f64::from(approach) } else { 0.0 };
                let warm = cache.points[point];
                let depth = f64::from(p.depth);
                // A sliding contact's allowance shrinks with its start-of-step slip speed: 0.05 − 0.0026264·(v_t − 1),
                // floored at −0.002472 (NEXTGEN-MEASURE round 5: slides of 5 to 30 stud/s, any μ, size or yaw).
                let relative = start(1) - start(0);
                let slip = f64::from((relative - normal * relative.dot(normal)).length());
                let allowance = (ALLOWANCE - SLIDE_ALLOWANCE * (slip - 1.0).max(0.0)).max(SLIDE_ALLOWANCE_FLOOR);
                let shift = if depth > allowance { (depth - allowance) * RESOLUTION } else { 0.0 };
                let make = |axis: Vec3, target: f64, kind: Kind, lagged: f64| {
                    let mut eq = Eq { body: [FIXED; 2], local: [FIXED; 2], j: [[0.0; 6]; 2], target, lo: 0.0, hi: f64::INFINITY,
                        alpha: 0.0, rho: 0.0, k: 0.0, mu: 0.0, kind, friction: f64::from(friction), mass, lagged, shift: 0.0,
                        angular: false, joint: false, owner: None, block: 0, scale: JOINT_PENALTY, position_scale: JOINT_PENALTY, positional: false, sign: 1.0, boundary: 0.0, write: Write::None, active: false, p: 0.0, h: [0.0; 3] };
                    let jac = [row6(-axis, offsets[0].cross(-axis)), row6(axis, offsets[1].cross(axis))];
                    for side in 0..2 {
                        if solved[side] {
                            eq.body[side] = ends[side] as u32;
                            eq.j[side] = jac[side];
                        } else {
                            eq.target -= f64::from(axis.dot(Self::fixed_velocity(bodies, ends[side], offsets[side])) * if side == 0 { -1.0 } else { 1.0 });
                            eq.boundary += Self::boundary_inverse_mass(bodies, ends[side], offsets[side], axis);
                        }
                    }
                    eq
                };
                let lagged = f64::from(warm.normal);
                let mut n = make(normal, bounce, Kind::Normal, lagged);
                n.shift = shift;
                n.mu = lagged * f64::from(dt);
                n.write = Write::Point { pair: pair_index as u32, point: point as u8, t1, t2 };
                let mut first = make(t1, 0.0, Kind::Tangent, lagged);
                let mut second = make(t2, 0.0, Kind::TangentSecond, lagged);
                first.lo = f64::NEG_INFINITY;
                second.lo = f64::NEG_INFINITY;
                first.mu = f64::from(warm.tangent.dot(t1) * dt);
                second.mu = f64::from(warm.tangent.dot(t2) * dt);
                self.eqs.extend([n, first, second]);
            }
            for (side, &id) in ends.iter().enumerate() {
                if solved[side] { bodies.meta[id].contact = true; }
            }
            if solved[0] && solved[1] { islands.join(i, j); }
        }
        for (index, row) in rows.iter_mut().enumerate() {
            let [a, b] = row.bodies;
            if !row.valid() || !bodies.live(a) || !bodies.live(b) || bodies.meta[a].world != bodies.meta[b].world || bodies.meta[a].held || bodies.meta[b].held
                || !bodies.meta[a].prepared && !bodies.meta[b].prepared || (bodies.inv_mass[a] == 0.0 && bodies.inv_mass[b] == 0.0) {
                row.impulse = 0.0;
                continue;
            }
            let Some((_, dt)) = tick.pair(bodies, [a, b]) else { continue };
            let mut jacobian = row.jacobian;
            if a == b {
                let [first, second] = jacobian;
                jacobian = [super::rows::Jacobian { linear: first.linear + second.linear, angular: first.angular + second.angular }, Default::default()];
            }
            let ends = if a == b { [a, a] } else { [a, b] };
            let solved = [Self::stepping(bodies, ends[0], tick), a != b && Self::stepping(bodies, ends[1], tick)];
            if !solved[0] && !solved[1] { continue; }
            bodies.meta[a].constrained = true;
            bodies.meta[b].constrained = true;
            let mass = Self::reference_mass(bodies, ends, solved);
            let angular = jacobian.iter().all(|j| j.linear == Vec3::ZERO);
            // 0.3 stud per step by default: solver-probes/joint-offset's 2-stud gap closed 0.3 on each birth step, the coarse
            // one included. A source with another measured cap passes it (CONSTRAINTS-A's rail edits).
            let limit = row.position_cap.map_or(if angular { f64::INFINITY } else { JOINT_STEP }, |cap| f64::from(cap.abs()));
            // The row sources give the legacy solver's pose speed, −error·(1 − 9^−ticks)/dt for a linear row; the Next
            // Generation solver targets the error itself, at most 0.3 stud a step (solver-probes/joint-offset).
            let ticks = (240.0 * dt).round().max(1.0) as i32;
            let fraction = if angular { 1.0 } else { 1.0 - (1.0f64 / 9.0).powi(ticks) };
            let mut eq = Eq { body: [FIXED; 2], local: [FIXED; 2], j: [[0.0; 6]; 2], target: f64::from(row.target),
                lo: f64::from(row.min_impulse), hi: f64::from(row.max_impulse), alpha: 0.0, rho: 0.0, k: 0.0, mu: 0.0, kind: Kind::Bounded,
                friction: 0.0, mass, lagged: 0.0, shift: row.error.map(|error| -f64::from(error))
                    .or_else(|| row.position_target.map(|t| f64::from(t) * f64::from(dt) / fraction)).map_or(0.0, |shift| shift.clamp(-limit, limit)),
                angular, joint: true, owner: row.mechanism, block: row.block, scale: row.penalty_scale.map_or(JOINT_PENALTY, f64::from),
                position_scale: row.position_penalty_scale.or(row.penalty_scale).map_or(JOINT_PENALTY, f64::from), positional: row.error.is_some() || row.position_target.is_some(), sign: 1.0, boundary: 0.0,
                write: Write::Row(index as u32), active: false, p: 0.0, h: [0.0; 3] };
            eq.lagged = (f64::from(row.impulse) / f64::from(dt)).abs();
            let h = f64::from(dt);
            if let Some(force) = row.force {
                // Backward Euler of f = −k·(x + h·J v) − d·J v: impulse h·f, Hessian weight h·(d + h·k).
                let (k, d) = (f64::from(force.stiffness), f64::from(force.damping));
                eq.kind = Kind::Force;
                eq.positional = false;
                eq.k = h * (d + h * k);
                eq.alpha = h * k * f64::from(force.extension);
                eq.target = 0.0;
                eq.hi = f64::from(force.max_force).abs() * h;
                eq.lo = -eq.hi;
                eq.shift = 0.0;
            } else if row.min_impulse == row.max_impulse {
                eq.kind = Kind::Prescribed;
                eq.shift = 0.0;
                eq.positional = false;
            } else if row.min_impulse == 0.0 && row.max_impulse == f32::INFINITY {
                // A one-sided row (a limit, a taut rope) behaves as a contact's normal: slack, it keeps its penalty in
                // the matrix and applies no force.
                eq.kind = Kind::Normal;
            } else if row.min_impulse == f32::NEG_INFINITY && row.max_impulse == 0.0 {
                // The same row authored from the other side: solve it flipped.
                eq.kind = Kind::Normal;
                eq.sign = -1.0;
                eq.shift = -eq.shift;
                eq.lo = 0.0;
                eq.hi = f64::INFINITY;
            }
            for side in 0..2 {
                let jac = jacobian[side];
                if solved[side] {
                    eq.body[side] = ends[side] as u32;
                    eq.j[side] = row6(jac.linear, jac.angular);
                } else if side == 0 || a != b {
                    let id = ends[side];
                    let v = if bodies.inv_mass[id] > 0.0 && !bodies.meta[id].prepared { (Vec3::ZERO, Vec3::ZERO) } else { (bodies.velocity.linear[id], bodies.velocity.spin[id]) };
                    eq.target -= f64::from(jac.linear.dot(v.0) + jac.angular.dot(v.1));
                }
            }
            if eq.sign < 0.0 {
                // After the fixed ends' motion is folded into the target, so the whole row flips.
                eq.target = -eq.target;
                for x in eq.j.iter_mut().flatten() { *x = -*x; }
            }
            if solved[0] && solved[1] { islands.join(a, b); }
            self.eqs.push(eq);
        }
        if self.eqs.is_empty() { return; }
        self.partition(bodies, tick);
        for island in 0..self.islands.len() {
            self.solve_island(bodies, contacts, rows, island, gravity);
        }
        if let Some(trace) = &mut self.trace { trace.flush(); }
    }

    /// The mass a row's penalty is scaled by: its solved end's, the lighter of two solved ends'.
    fn reference_mass(bodies: &Bodies, ends: [BodyId; 2], solved: [bool; 2]) -> f64 {
        let mass = |side: usize| f64::from(bodies.meta[ends[side]].mass);
        match solved {
            [true, true] => mass(0).min(mass(1)),
            [true, false] => mass(0),
            _ => mass(1),
        }
    }

    /// Group the rows into islands of solved bodies joined by rows with two solved ends.
    fn partition(&mut self, bodies: &Bodies, tick: Substep) {
        let count = bodies.meta.len();
        if self.slot.len() < count { self.slot.resize(count, FIXED); self.parent.resize(count, FIXED); }
        self.members.clear();
        for eq in &self.eqs {
            for &id in &eq.body {
                if id != FIXED && self.slot[id as usize] == FIXED {
                    self.slot[id as usize] = self.members.len() as u32;
                    self.parent[id as usize] = id;
                    self.members.push(id as usize);
                }
            }
        }
        fn root(parent: &mut [u32], mut id: u32) -> u32 {
            while parent[id as usize] != id {
                parent[id as usize] = parent[parent[id as usize] as usize];
                id = parent[id as usize];
            }
            id
        }
        for eq in &self.eqs {
            if eq.body[0] != FIXED && eq.body[1] != FIXED && eq.body[0] != eq.body[1] {
                let (a, b) = (root(&mut self.parent, eq.body[0]), root(&mut self.parent, eq.body[1]));
                if a != b { self.parent[a.max(b) as usize] = a.min(b); }
            }
        }
        // Island index per root, then counting sorts of bodies and rows by island (no allocation once warm).
        self.islands.clear();
        let members = self.members.len();
        self.order.clear();
        self.order.resize(members, FIXED);
        self.member_island.clear();
        for k in 0..members {
            let id = self.members[k] as u32;
            let r = root(&mut self.parent, id);
            let rk = self.slot[r as usize] as usize;
            if self.order[rk] == FIXED {
                self.order[rk] = self.islands.len() as u32;
                let stride = tick.duration(bodies.meta[r as usize].clock()).map_or(4, |(stride, _)| stride);
                self.islands.push(Island { stride, ..Island::default() });
            }
            self.member_island.push(self.order[rk]);
        }
        let islands = self.islands.len();
        self.counts.clear();
        self.counts.resize(2 * islands, 0);
        for &k in &self.member_island { self.counts[k as usize] += 1; }
        for eq in &self.eqs {
            let body = if eq.body[0] != FIXED { eq.body[0] } else { eq.body[1] };
            self.counts[islands + self.member_island[self.slot[body as usize] as usize] as usize] += 1;
        }
        let (mut bodies_at, mut eqs_at) = (0u32, 0u32);
        for k in 0..islands {
            let (nb, ne) = (self.counts[k], self.counts[islands + k]);
            self.islands[k].bodies = (bodies_at, bodies_at + nb);
            self.islands[k].eqs = (eqs_at, eqs_at + ne);
            self.counts[k] = bodies_at;
            self.counts[islands + k] = eqs_at;
            bodies_at += nb;
            eqs_at += ne;
        }
        // Place bodies; each one's local index is its offset inside its island.
        self.member_local.clear();
        self.member_local.resize(members, 0);
        self.sorted_members.clear();
        self.sorted_members.resize(members, 0);
        for k in 0..members {
            let island = self.member_island[k] as usize;
            let at = self.counts[island];
            self.counts[island] += 1;
            self.sorted_members[at as usize] = self.members[k];
            self.member_local[k] = at - self.islands[island].bodies.0;
        }
        // Place rows in their original order inside each island, so a point's three rows stay together.
        self.sorted.clear();
        self.sorted.resize(self.eqs.len(), self.eqs[0]);
        for e in 0..self.eqs.len() {
            let mut eq = self.eqs[e];
            let body = if eq.body[0] != FIXED { eq.body[0] } else { eq.body[1] };
            let island = self.member_island[self.slot[body as usize] as usize] as usize;
            for side in 0..2 {
                eq.local[side] = if eq.body[side] == FIXED { FIXED } else { self.member_local[self.slot[eq.body[side] as usize] as usize] };
            }
            let at = self.counts[islands + island];
            self.counts[islands + island] += 1;
            self.sorted[at as usize] = eq;
        }
        std::mem::swap(&mut self.eqs, &mut self.sorted);
        std::mem::swap(&mut self.members, &mut self.sorted_members);
        for &id in &self.members { self.slot[id] = FIXED; }
    }

    fn solve_island(&mut self, bodies: &mut Bodies, contacts: &mut Contacts, rows: &mut [Row], island: usize, gravity: Vec3) {
        let Island { bodies: (b0, b1), eqs: (e0, e1), stride } = self.islands[island];
        let dt = stride as f64 / FINE;
        let dt32 = stride as f32 / 240.0;
        let g = f64::from(gravity.length());
        let n = (b1 - b0) as usize;
        let local = &mut self.local;
        local.clear();
        for &id in &self.members[b0 as usize..b1 as usize] {
            local.id.push(id);
            let mass = f64::from(bodies.meta[id].mass);
            local.m.push(mass);
            local.inv_m.push(f64::from(bodies.inv_mass[id]));
            local.inertia.push(mat(bodies.world_body(id).inertia));
            local.inv_inertia.push(mat(bodies.inv_inertia[id]));
            let (linear, spin) = (bodies.velocity.linear[id], bodies.velocity.spin[id]);
            local.vt.push(row6(linear, spin));
            let start = if bodies.meta[id].pair_epoch == bodies.pair_epoch { bodies.before_contact_forces.linear[id] } else { linear - gravity * dt32 };
            local.v0.push(row6(start, spin));
        }
        local.v.extend_from_slice(&local.v0);
        let eqs = &mut self.eqs[e0 as usize..e1 as usize];
        // Joint and mover rows share a block penalty: PenaltyScaling·μ̄ with μ̄ = rows / trace(J M⁻¹ Jᵀ) over the rows
        // a source emitted together for one pair (NEXTGEN-MEASURE §13: 249.99 on ball-socket, hinge, prismatic, rod,
        // motor, servo and mover rows). A block is a run of rows with the same owner and bodies.
        let mut e = 0;
        while e < eqs.len() {
            let mut end = e + 1;
            if eqs[e].joint {
                while end < eqs.len() && eqs[end].joint && eqs[end].owner == eqs[e].owner && eqs[end].body == eqs[e].body && eqs[end].block == eqs[e].block { end += 1; }
                let trace: f64 = (e..end).map(|r| Self::inverse_mass(local, &eqs[r])).sum();
                let block = if trace > 0.0 { (end - e) as f64 / trace } else { 0.0 };
                for row in &mut eqs[e..end] { row.mass = block; }
            }
            e = end;
        }
        // Start penalty and compliance per row (fixed for the step).
        for eq in eqs.iter_mut().filter(|eq| !matches!(eq.kind, Kind::Force | Kind::Prescribed)) {
            let w = Self::inverse_mass(local, eq);
            let effective = if w > 0.0 { 1.0 / w } else { 0.0 };
            if eq.joint {
                // ρ = max(PenaltyScaling·μ̄, Penalty·|λ_prev|/240²); the multiplier starts at zero (NEXTGEN-MEASURE: hanging
                // chains of 2 to 8 bodies, mass ratios 0.01 to 100, 240 and 60 Hz).
                let _ = effective;
                eq.rho = (eq.scale * eq.mass).max(PENALTY * eq.lagged / (FINE * FINE)).max(1e-12);
                eq.alpha = if eq.mass > 0.0 { JOINT_COMPLIANCE / eq.mass } else { JOINT_COMPLIANCE * w };
                eq.mu = 0.0;
            } else {
                // A contact carries max(m·g, its lagged force); a new one the force that stops its start velocity error
                // within the step, plus its weight (bounces of 2 to 87 stud/s at 60 and 120 Hz fit to 1e-6).
                let c0 = Self::jv(local, eq, &local.v0) - eq.target;
                let force = if eq.lagged > 0.0 { (eq.mass * g).max(eq.lagged) } else { eq.mass * g + effective * c0.abs() / dt };
                eq.rho = (PENALTY * force / (FINE * FINE)).max(effective).max(1e-12);
                eq.alpha = CONTACT_COMPLIANCE * (w + eq.boundary);
            }
            eq.k = 1.0 / (1.0 / eq.rho + eq.alpha);
        }
        Self::share_tangent_penalties(eqs);
        let iterations = DUAL_ITERATIONS * stride;
        let cap = LINEAR_ITERATIONS * stride;
        if n > 2 {
            self.blocks.structure(eqs);
            self.blocks.prepare(local, eqs, n);
        }
        let coupled = eqs.iter().any(|eq| eq.local[0] != FIXED && eq.local[1] != FIXED && eq.local[0] != eq.local[1]);
        let solver = match n { _ if !coupled => trace::Solver::BlockDiagonal, 2 => trace::Solver::TwoBody, 3 => trace::Solver::Pcr, _ => trace::Solver::PcrSimd };
        let mut log = self.trace.as_ref().map(|_| trace::Step::new(self.frame, self.world_phase, island, dt, n, eqs, &local.m, iterations, cap));
        let tracing = log.is_some();
        for iteration in 0..iterations {
            let before = log.as_ref().map(|_| Self::objective(local, eqs, &local.v, dt));
            let stats = log.as_ref().map(|_| Self::kkt(local, eqs, dt));
            // One Newton step per dual iteration, from the previous iterate. A slack unilateral row keeps its penalty in
            // the matrix and only loses its force, so a body leaving a warm contact moves a fraction μ/(μ+K) of the way
            // per iteration (NEXTGEN-MEASURE round 4: a leaving ball's push 3.27·r^28 = 0.797101 measured exactly).
            let linear_stats = Self::newton(local, eqs, &mut self.grad, &mut self.delta, &mut self.dense, &mut self.diag, &mut self.pcr, &mut self.blocks, n, cap, tracing);
            for (v, delta) in local.v.iter_mut().zip(self.delta.chunks_exact(6)) {
                for (x, d) in v.iter_mut().zip(delta) { *x += d; }
            }
            Self::dual_update(local, eqs);
            if let (Some(log), Some(before), Some(stats)) = (log.as_mut(), before, stats) {
                let after = Self::objective(local, eqs, &local.v, dt);
                let error = eqs.iter().filter(|eq| eq.kind != Kind::TangentSecond && eq.kind != Kind::Tangent)
                    .map(|eq| (Self::jv(local, eq, &local.v) - eq.target).abs() * dt).fold(0.0, f64::max);
                log.iteration(iteration, stats, linear_stats, solver, before, after, error);
            }
        }
        // Position stage: one Newton step from no displacement, mass^0.3 weights, the measured stiffness per row.
        self.pos_out.clear();
        let any_shift = eqs.iter().any(|eq| eq.shift != 0.0 || eq.positional || (!eq.joint && eq.kind == Kind::Normal));
        if any_shift {
            Self::position_stage(local, eqs, g, dt, &mut self.pos_weights, &mut self.pos_rows, &mut self.pos_out,
                &mut self.grad, &mut self.delta, &mut self.dense, &mut self.diag, &mut self.pcr, &mut self.blocks, n, cap);
            if let Some(log) = log.as_mut() { log.position(local, eqs, &self.pos_out, dt); }
        }
        // Write back.
        for (l, &id) in local.id.iter().enumerate() {
            let v = local.v[l];
            bodies.velocity.linear[id] = Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32);
            bodies.velocity.spin[id] = Vec3::new(v[3] as f32, v[4] as f32, v[5] as f32);
            if let Some(dx) = self.pos_out.get(l) {
                bodies.correction.linear[id] = Vec3::new((dx[0] / dt) as f32, (dx[1] / dt) as f32, (dx[2] / dt) as f32);
                bodies.correction.spin[id] = Vec3::new((dx[3] / dt) as f32, (dx[4] / dt) as f32, (dx[5] / dt) as f32);
            }
        }
        for e in 0..eqs.len() {
            match eqs[e].write {
                Write::Point { pair, point, t1, t2 } => {
                    let cache = &mut contacts.current[pair as usize].1;
                    let impulse = &mut cache.points[point as usize];
                    impulse.normal = (eqs[e].mu / dt) as f32;
                    let (a, b) = (eqs.get(e + 1).map_or(0.0, |t| t.mu), eqs.get(e + 2).map_or(0.0, |t| t.mu));
                    impulse.tangent = (t1 * a as f32 + t2 * b as f32) / dt32;
                }
                Write::Row(index) => rows[index as usize].impulse = (eqs[e].sign * eqs[e].mu) as f32,
                Write::None => {}
            }
        }
        if let Some(log) = log && let Some(trace) = &mut self.trace { trace.write(log.finish(local, &self.pos_out, dt), self.solves); }
        self.solves += 1;
    }

    /// A contact point's two tangent rows take its normal's penalty so the friction disc stays isotropic. Only a contact
    /// normal followed by its own tangent pair shares: a one-sided joint row is a `Normal` too.
    fn share_tangent_penalties(eqs: &mut [Eq]) {
        for e in 0..eqs.len() {
            if eqs[e].kind == Kind::Normal && !eqs[e].joint && e + 2 < eqs.len() && eqs[e + 1].kind == Kind::Tangent && eqs[e + 2].kind == Kind::TangentSecond {
                let (k, rho) = (eqs[e].k, eqs[e].rho);
                for row in &mut eqs[e + 1..e + 3] { row.k = k; row.rho = rho; }
            }
        }
    }

    fn inverse_mass(local: &Local, eq: &Eq) -> f64 {
        let mut w = 0.0;
        for side in 0..2 {
            let l = eq.local[side];
            if l == FIXED { continue; }
            let l = l as usize;
            let j = &eq.j[side];
            w += local.inv_m[l] * (j[0] * j[0] + j[1] * j[1] + j[2] * j[2]);
            let a = mul3(&local.inv_inertia[l], [j[3], j[4], j[5]]);
            w += a[0] * j[3] + a[1] * j[4] + a[2] * j[5];
        }
        w
    }

    #[inline]
    fn jv(_local: &Local, eq: &Eq, v: &[[f64; 6]]) -> f64 {
        let mut s = 0.0;
        for side in 0..2 {
            if eq.local[side] != FIXED { s += dot6(&eq.j[side], &v[eq.local[side] as usize]); }
        }
        s
    }

    /// Evaluate each row at the current velocities: its impulse and its Hessian weight, for the active set.
    fn evaluate(local: &Local, eqs: &mut [Eq]) {
        let mut e = 0;
        while e < eqs.len() {
            match eqs[e].kind {
                Kind::Normal | Kind::Bounded => {
                    let eq = &mut eqs[e];
                    let c = Self::jv(local, eq, &local.v) - eq.target + eq.alpha * eq.mu;
                    let y = eq.mu - eq.k * c;
                    if eq.kind == Kind::Normal {
                        eq.p = y.max(0.0);
                        eq.h = [eq.k, 0.0, 0.0];
                    } else if y > eq.lo && y < eq.hi {
                        eq.p = y; eq.h = [eq.k, 0.0, 0.0];
                    } else {
                        // A saturated bound enters the Newton step as a quadratic of stiffness k·|bound|/|y|, re-weighted
                        // every iteration (NEXTGEN-MEASURE §13: friction, MaxForce movers, hinge motors).
                        let bound = y.clamp(eq.lo, eq.hi);
                        eq.p = bound;
                        let weight = if bound != 0.0 && bound.signum() == y.signum() { eq.k * bound.abs() / y.abs() } else { 0.0 };
                        eq.h = [weight, 0.0, 0.0];
                    }
                    e += 1;
                }
                Kind::Tangent => {
                    // Isotropic friction disc of radius μ·λn (spec §12.2; a belt parcel's first impact gives vx/(Jn/m) =
                    // 0.5500001 for μ 0.55). Steady slides lose 0.1 % more in Roblox (open).
                    let normal = if e > 0 && eqs[e - 1].kind == Kind::Normal { Some(eqs[e - 1]) } else { None };
                    let bound = normal.map_or(0.0, |n| n.friction * n.mu.max(0.0));
                    let (c1, c2) = (Self::jv(local, &eqs[e], &local.v) - eqs[e].target + eqs[e].alpha * eqs[e].mu,
                        Self::jv(local, &eqs[e + 1], &local.v) - eqs[e + 1].target + eqs[e + 1].alpha * eqs[e + 1].mu);
                    let k = eqs[e].k;
                    let y = [eqs[e].mu - k * c1, eqs[e + 1].mu - k * c2];
                    let size = y[0].hypot(y[1]);
                    if bound <= 0.0 {
                        eqs[e].p = 0.0; eqs[e + 1].p = 0.0; eqs[e].h = [0.0; 3];
                    } else if size <= bound {
                        eqs[e].p = y[0]; eqs[e + 1].p = y[1]; eqs[e].h = [k, 0.0, k];
                    } else {
                        // Sliding: the impulse is the bound along y, with an isotropic curvature k·bound/|y| (not the
                        // projection's exact Jacobian, whose zero curvature along the slip makes a box on a 20° incline
                        // tip back and forth between iterations). This converges to Roblox's incline creep (-0.00104,
                        // -0.00365) stud/s and spin 0.00112 rad/s and to the sliding box's spin -0.000654 rad/s.
                        let s = bound / size;
                        eqs[e].p = y[0] * s; eqs[e + 1].p = y[1] * s;
                        eqs[e].h = [k * s, 0.0, k * s];
                    }
                    eqs[e + 1].h = [0.0; 3];
                    e += 2;
                }
                Kind::Force => {
                    let eq = &mut eqs[e];
                    let free = -(eq.alpha + eq.k * (Self::jv(local, eq, &local.v) - eq.target));
                    if free.abs() <= eq.hi { eq.p = free; eq.h = [eq.k, 0.0, 0.0]; }
                    else { eq.p = free.signum() * eq.hi; eq.h = [eq.k * eq.hi / free.abs(), 0.0, 0.0]; }
                    e += 1;
                }
                Kind::Prescribed => {
                    let eq = &mut eqs[e];
                    eq.p = eq.lo;
                    eq.h = [0.0; 3];
                    e += 1;
                }
                Kind::TangentSecond => e += 1,
            }
        }
    }

    /// One Newton step on the augmented-Lagrangian subproblem at the current velocities: delta = −H⁻¹·gradient.
    /// Returns the linear iterations, the linear residual and the mass-normalised gradient norm.
    #[allow(clippy::too_many_arguments)]
    fn newton(local: &Local, eqs: &mut [Eq], grad: &mut Vec<f64>, delta: &mut Vec<f64>, dense: &mut Vec<f64>, diag: &mut Vec<f64>,
        pcr: &mut linear::Pcr, blocks: &mut Blocks, n: usize, cap: usize, compute_gradient: bool) -> (usize, f64, f64) {
        Self::evaluate(local, eqs);
        let dof = 6 * n;
        if grad.len() < dof { grad.resize(dof, 0.0); } else { grad.truncate(dof); }
        for l in 0..n {
            let (v, vt) = (&local.v[l], &local.vt[l]);
            for c in 0..3 { grad[6 * l + c] = local.m[l] * (v[c] - vt[c]); }
            let w = [v[3] - vt[3], v[4] - vt[4], v[5] - vt[5]];
            let iw = mul3(&local.inertia[l], w);
            for c in 0..3 { grad[6 * l + 3 + c] = iw[c]; }
        }
        for eq in eqs.iter() {
            if eq.p == 0.0 { continue; }
            for side in 0..2 {
                if eq.local[side] == FIXED { continue; }
                let l = eq.local[side] as usize;
                for c in 0..6 { grad[6 * l + c] -= eq.j[side][c] * eq.p; }
            }
        }
        let gradient = if compute_gradient {
            let mut sum = 0.0;
            for l in 0..n {
                for c in 0..3 { sum += (grad[6 * l + c] * local.inv_m[l]).powi(2); }
                let a = mul3(&local.inv_inertia[l], [grad[6 * l + 3], grad[6 * l + 4], grad[6 * l + 5]]);
                sum += a[0] * a[0] + a[1] * a[1] + a[2] * a[2];
            }
            sum.sqrt()
        } else { 0.0 };
        if delta.len() < dof { delta.resize(dof, 0.0); }
        let rhs: &mut Vec<f64> = grad;
        for x in rhs.iter_mut() { *x = -*x; }
        if n <= 2 {
            dense.clear();
            dense.resize(dof * dof, 0.0);
            for l in 0..n {
                for c in 0..3 { dense[(6 * l + c) * dof + 6 * l + c] = local.m[l]; }
                let i = &local.inertia[l];
                for r in 0..3 { for c in 0..3 { dense[(6 * l + 3 + r) * dof + 6 * l + 3 + c] = i[c * 3 + r]; } }
            }
            let mut e = 0;
            while e < eqs.len() {
                let eq = &eqs[e];
                if eq.kind == Kind::Tangent {
                    let pair = [eqs[e], eqs[e + 1]];
                    let h = eq.h;
                    let weight = [[h[0], h[1]], [h[1], h[2]]];
                    for a in 0..2 { for b in 0..2 {
                        if weight[a][b] == 0.0 { continue; }
                        Self::add_outer(dense, dof, &pair[a], &pair[b], weight[a][b]);
                    } }
                    e += 2;
                    continue;
                }
                if eq.h[0] != 0.0 { Self::add_outer(dense, dof, eq, eq, eq.h[0]); }
                e += 1;
            }
            delta[..dof].copy_from_slice(rhs);
            if !linear::cholesky(dense, delta, dof) { delta[..dof].fill(0.0); }
            return (0, 0.0, gradient);
        }
        // Block-sparse Hessian: one 6x6 block per body and per coupled pair, assembled once per Newton step, so each PCR
        // iteration costs the island's blocks rather than its rows.
        let deviated = blocks.assemble(local, eqs, n);
        if blocks.pairs.is_empty() {
            // No row couples two solved bodies: Roblox switches to its per-body direct solve (Direct_BlockDiagonal)
            // whatever the group's size (NEXTGEN-MEASURE round 4; CORE s33 g2_fast120).
            let active = blocks.active_diag();
            dense.resize(36, 0.0);
            for l in 0..n {
                let col_block = &active[l];
                for r in 0..6 {
                    for c in 0..6 {
                        dense[6 * r + c] = col_block[6 * c + r];
                    }
                }
                let x = &mut delta[6 * l..6 * l + 6];
                x.copy_from_slice(&rhs[6 * l..6 * l + 6]);
                if !linear::cholesky(dense, x, 6) { x.fill(0.0); }
            }
            return (0, 0.0, gradient);
        }
        let inv_diag: &[f64] = if deviated {
            diag.clear();
            diag.reserve(dof);
            for l in 0..n {
                let block = &blocks.diag[l];
                for c in 0..6 {
                    let d = block[c * 7];
                    diag.push(if d > 0.0 { 1.0 / d } else { 0.0 });
                }
            }
            diag
        } else {
            &blocks.base_inv_diag
        };
        let stop = linear::Stop { relative: LINEAR_RELATIVE, absolute: LINEAR_ABSOLUTE, cap };
        let result = pcr.solve(dof, rhs, inv_diag, delta, stop, |x, y| blocks.product(n, x, y));
        (result.iterations, result.residual, gradient)
    }

    fn add_outer(dense: &mut [f64], dof: usize, a: &Eq, b: &Eq, weight: f64) {
        for sa in 0..2 {
            if a.local[sa] == FIXED { continue; }
            let la = a.local[sa] as usize;
            for sb in 0..2 {
                if b.local[sb] == FIXED { continue; }
                let lb = b.local[sb] as usize;
                for r in 0..6 {
                    let x = a.j[sa][r] * weight;
                    if x == 0.0 { continue; }
                    let row = &mut dense[(6 * la + r) * dof + 6 * lb..(6 * la + r) * dof + 6 * lb + 6];
                    for (cell, j) in row.iter_mut().zip(&b.j[sb]) { *cell += x * j; }
                }
            }
        }
    }

    /// The multiplier update after each Newton step: μ ← proj(μ − k·(J v − target + α·μ)) (fitted to Roblox's logged
    /// iterates of a bounce to float32 precision; the same as λ ← K·(C + λ/ρ) in position units).
    fn dual_update(local: &Local, eqs: &mut [Eq]) {
        let mut e = 0;
        while e < eqs.len() {
            match eqs[e].kind {
                Kind::Normal => {
                    let eq = &mut eqs[e];
                    let c = Self::jv(local, eq, &local.v) - eq.target + eq.alpha * eq.mu;
                    eq.mu = (eq.mu - eq.k * c).max(0.0);
                    e += 1;
                }
                Kind::Bounded => {
                    let eq = &mut eqs[e];
                    let c = Self::jv(local, eq, &local.v) - eq.target + eq.alpha * eq.mu;
                    eq.mu = (eq.mu - eq.k * c).clamp(eq.lo, eq.hi);
                    e += 1;
                }
                Kind::Tangent => {
                    let bound = if e > 0 && eqs[e - 1].kind == Kind::Normal { eqs[e - 1].friction * eqs[e - 1].mu.max(0.0) } else { 0.0 };
                    let k = eqs[e].k;
                    let c1 = Self::jv(local, &eqs[e], &local.v) - eqs[e].target + eqs[e].alpha * eqs[e].mu;
                    let c2 = Self::jv(local, &eqs[e + 1], &local.v) - eqs[e + 1].target + eqs[e + 1].alpha * eqs[e + 1].mu;
                    let y = [eqs[e].mu - k * c1, eqs[e + 1].mu - k * c2];
                    let size = y[0].hypot(y[1]);
                    let s = if size > bound && size > 0.0 { bound / size } else { 1.0 };
                    eqs[e].mu = y[0] * s;
                    eqs[e + 1].mu = y[1] * s;
                    e += 2;
                }
                Kind::Force => {
                    let eq = &mut eqs[e];
                    eq.mu = (-(eq.alpha + eq.k * (Self::jv(local, eq, &local.v) - eq.target))).clamp(eq.lo, eq.hi);
                    e += 1;
                }
                Kind::Prescribed => {
                    eqs[e].mu = eqs[e].lo;
                    e += 1;
                }
                Kind::TangentSecond => e += 1,
            }
        }
    }

    /// Roblox's logged objective terms: `½ Σ m|v − ṽ|²` and `Σ k·c·(c/2 − μ/ρ)` over the counted rows (NEXTGEN-MEASURE).
    fn objective(local: &Local, eqs: &[Eq], v: &[[f64; 6]], _dt: f64) -> (f64, f64) {
        let mut inertial = 0.0;
        for (l, (v, vt)) in v.iter().zip(&local.vt).enumerate().take(local.id.len()) {
            let d: [f64; 6] = std::array::from_fn(|c| v[c] - vt[c]);
            inertial += 0.5 * local.m[l] * (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]);
            let iw = mul3(&local.inertia[l], [d[3], d[4], d[5]]);
            inertial += 0.5 * (iw[0] * d[3] + iw[1] * d[4] + iw[2] * d[5]);
        }
        let mut al = 0.0;
        for eq in eqs {
            let c = Self::jv(local, eq, v) - eq.target;
            if eq.kind == Kind::Normal && c - eq.mu / eq.rho >= 0.0 && eq.mu == 0.0 { continue; }
            if (eq.kind == Kind::Tangent || eq.kind == Kind::TangentSecond) && eq.mu == 0.0 && c == 0.0 { continue; }
            al += eq.k * c * (0.5 * c - eq.mu / eq.rho);
        }
        (inertial, al)
    }

    /// Stationarity `|(v − ṽ) − M⁻¹ Σ Jᵀμ|` and feasibility `max |J v − t + αμ|·dt` at the start of an iteration.
    fn kkt(local: &Local, eqs: &[Eq], dt: f64) -> (f64, f64) {
        let n = local.id.len();
        let mut force = vec![[0.0f64; 6]; n];
        let mut feasibility = 0.0f64;
        for eq in eqs {
            for side in 0..2 {
                if eq.local[side] == FIXED { continue; }
                let l = eq.local[side] as usize;
                for c in 0..6 { force[l][c] += eq.j[side][c] * eq.mu; }
            }
            let c = Self::jv(local, eq, &local.v) - eq.target + eq.alpha * eq.mu;
            if eq.kind == Kind::Normal && c > 0.0 { continue; }
            feasibility = feasibility.max(c.abs() * dt);
        }
        let mut stationarity = 0.0f64;
        for (l, f) in force.iter().enumerate().take(n) {
            let a = mul3(&local.inv_inertia[l], [f[3], f[4], f[5]]);
            let response = [f[0] * local.inv_m[l], f[1] * local.inv_m[l], f[2] * local.inv_m[l], a[0], a[1], a[2]];
            for ((v, vt), r) in local.v[l].iter().zip(&local.vt[l]).zip(response) { stationarity = stationarity.max((v - vt - r).abs()); }
        }
        (stationarity, feasibility)
    }

    /// The position stage (spec §5.4, §6): `Δx = (W + Σ K·JᵀJ)⁻¹ Σ K·J·shift`, W = m^0.3 per body.
    #[allow(clippy::too_many_arguments)]
    fn position_stage(local: &Local, eqs: &mut [Eq], g: f64, dt: f64, weights: &mut Local, rows: &mut Vec<Eq>, out: &mut Vec<[f64; 6]>,
        grad: &mut Vec<f64>, delta: &mut Vec<f64>, dense: &mut Vec<f64>,
        diag: &mut Vec<f64>, pcr: &mut linear::Pcr, blocks: &mut Blocks, n: usize, cap: usize) {
        // Position weights stand in for the masses: a reused scratch Local with W in place of M.
        weights.clear();
        for l in 0..n {
            let m = local.m[l];
            let a = m.powf(POSITION_EXPONENT);
            weights.id.push(local.id[l]);
            weights.m.push(a);
            weights.inv_m.push(1.0 / a);
            let scale = a * POSITION_ANGULAR / m;
            weights.inertia.push(local.inertia[l].map(|x| x * scale));
            weights.inv_inertia.push(local.inv_inertia[l].map(|x| x / scale));
            weights.vt.push([0.0; 6]);
            weights.v.push([0.0; 6]);
        }
        // Rows: each position target as a bilateral (joints) or pushing (contacts) row with no multiplier.
        rows.clear();
        for eq in eqs.iter() {
            // Every contact normal stays in the matrix, inside the 0.05 allowance with a zero target and no force
            // (NEXTGEN-MEASURE round 5: the 5-stack's sink to 8.8e-6 stud with the island's PCR).
            if eq.shift == 0.0 && !eq.positional && (eq.joint || eq.kind != Kind::Normal) { continue; }
            let w = Self::inverse_mass(weights, eq);
            let mut row = *eq;
            row.mu = 0.0;
            row.alpha = 0.0;
            // In velocity units u = Δx/dt, as Roblox's PCR stop rule measures it.
            row.target = eq.shift / dt;
            row.k = if eq.joint {
                0.0
            } else {
                // 1/K = 1/ρ + c_pos·w with ρ = Penalty·max(m·g, |λ|)/240², λ this step's contact force: the ball and
                // face-down cube at rest to 4 digits (spec §5.4, §12.5) and the 15.5 stud/s bounce of solver-probes/bounce,
                // whose impact force raised the share from 0.836 to 0.934 (0.016717 stud against 0.016718).
                let force = (eq.mass * g).max(eq.mu.abs() / dt);
                // Floored at the row's effective pose mass when gravity and the contact force vanish (NEXTGEN-MEASURE).
                let floor = if w > 0.0 { 1.0 / w } else { 1e-12 };
                1.0 / (1.0 / (PENALTY * force / (FINE * FINE)).max(floor) + CONTACT_POSITION_COMPLIANCE * w)
            };
            row.rho = w;
            row.kind = if eq.joint && eq.kind != Kind::Normal { Kind::Bounded } else { Kind::Normal };
            // A bounded row keeps which side it may push (CONSTRAINTS-A: a stop must not pull in the position stage).
            row.lo = if eq.joint && eq.lo >= 0.0 { 0.0 } else { f64::NEG_INFINITY };
            row.hi = if eq.joint && eq.hi <= 0.0 { 0.0 } else { f64::INFINITY };
            row.active = true;
            rows.push(row);
        }
        // Joint rows: PenaltyScaling·μ̄ of their block on the position stage's weights (NEXTGEN-MEASURE round 4: the
        // unit-cube share 0.99582 against 0.9958 measured).
        let mut e = 0;
        while e < rows.len() {
            let mut end = e + 1;
            if rows[e].joint {
                while end < rows.len() && rows[end].joint && rows[end].owner == rows[e].owner && rows[end].body == rows[e].body && rows[end].block == rows[e].block { end += 1; }
                let trace: f64 = rows[e..end].iter().map(|row| row.rho).sum();
                let block = if trace > 0.0 { (end - e) as f64 / trace } else { 0.0 };
                let compliance = if block > 0.0 { JOINT_COMPLIANCE / block } else { 0.0 };
                for row in &mut rows[e..end] { row.k = 1.0 / (1.0 / (row.position_scale * block).max(1e-12) + compliance); }
            }
            e = end;
        }
        if n > 2 {
            blocks.structure(rows);
            blocks.prepare(weights, rows, n);
        }
        let _ = Self::newton(weights, rows, grad, delta, dense, diag, pcr, blocks, n, cap, false);
        out.clear();
        out.reserve(n);
        for l in 0..n {
            let base = 6 * l;
            out.push([delta[base] * dt, delta[base + 1] * dt, delta[base + 2] * dt, delta[base + 3] * dt, delta[base + 4] * dt, delta[base + 5] * dt]);
        }
    }

    /// Bring the island's speed band and contact islands to one rate (spec §3): each body near a contact or row takes the
    /// free-flight speed band of its size (impacts at 45 and 87 stud/s on a 2-stud ball ran at 60 and 120 Hz), and every
    /// body of a contact island steps at its fastest member's rate. Resting contacts run at 60 Hz.
    pub fn contact_rates(&mut self, bodies: &mut Bodies, islands: &mut Islands, pairs: &[super::broad::Pair], first: usize) {
        // A script write of a body's velocity or CFrame holds its island at 240 Hz for about 60 fine steps (spec §3,
        // §12.3: 240 Hz in 7 of 9 runs). ApplyImpulse does not.
        for id in self.written.drain(..) {
            if !bodies.live(id) || bodies.inv_mass[id] == 0.0 || !bodies.meta[id].prepared || !bodies.meta[id].near { continue; }
            let m = &mut bodies.meta[id];
            m.rate_change = Some(super::rows::RateChange::hold_fine(first, m.rate_change));
        }
        for pair in pairs {
            let (i, j) = (bodies.shapes[pair.0].body, bodies.shapes[pair.1].body);
            let dynamic = [i, j].map(|id| bodies.inv_mass[id] > 0.0 && bodies.meta[id].prepared && !bodies.meta[id].held);
            for (side, id) in [i, j].into_iter().enumerate() {
                if !dynamic[side] { continue; }
                // L is the body's extent along its velocity (NEXTGEN-MEASURE round 4: slabs at 60 stud/s, 4 studs long in
                // X 60 Hz, 1 stud 120 Hz; 240 Hz from 144 and 234 stud/s for L = 1 and 2).
                let velocity = bodies.velocity.linear[id];
                let speed = velocity.length();
                let along = velocity.normalize_or_zero();
                let extent = bodies.shapes[bodies.meta[id].shapes.clone()].iter()
                    .map(|c| 2.0 * (c.pose.rot.x_axis.dot(along).abs() * c.half.x + c.pose.rot.y_axis.dot(along).abs() * c.half.y + c.pose.rot.z_axis.dot(along).abs() * c.half.z))
                    .fold(0.0f32, f32::max);
                let extent = if extent > 0.0 { extent } else { bodies.meta[id].min_edge };
                let band = super::box_stride(speed, super::linear_speed_cut(extent));
                // An island steps up when it would turn more than 0.7741 rad in a step (spec §12.3, both bands).
                let spin = f64::from(bodies.velocity.spin[id].length());
                let turn = if spin * 4.0 / FINE <= ROTATION_STEP { 4 } else if spin * 2.0 / FINE <= ROTATION_STEP { 2 } else { 1 };
                let band = band.min(turn);
                let m = &mut bodies.meta[id];
                m.stride = m.stride.min(band);
            }
            if dynamic[0] && dynamic[1] { islands.join(i, j); }
        }
        for pair in pairs {
            for id in [bodies.shapes[pair.0].body, bodies.shapes[pair.1].body] {
                if bodies.inv_mass[id] > 0.0 && bodies.meta[id].prepared {
                    let root = islands.root(id);
                    islands.stride[root] = islands.stride[root].min(bodies.meta[id].stride);
                    islands.rate_change[root] = islands.rate_change[root].max(bodies.meta[id].rate_change);
                }
            }
        }
        for pair in pairs {
            for id in [bodies.shapes[pair.0].body, bodies.shapes[pair.1].body] {
                if bodies.inv_mass[id] > 0.0 && bodies.meta[id].prepared {
                    let root = islands.root(id);
                    bodies.meta[id].stride = islands.stride[root];
                    bodies.meta[id].rate_change = islands.rate_change[root];
                }
            }
        }
    }
}

/// Sleep (spec §9, §13): an island sleeps once every member has moved at most 0.320 stud/s and turned at most
/// 0.263 rad/s per step for the 31 frames since it was created or woken (0.322 stud/s and 0.273 rad/s stay awake).
/// A sleeping body keeps reporting its last velocity.
pub(super) const SLEEP_LINEAR: f32 = 0.321;
pub(super) const SLEEP_ANGULAR: f32 = 0.268;
pub(super) const SLEEP_TIME: f32 = 30.5 / 60.0;

pub(super) fn sleep(sleep: &mut super::sleep::Sleep, bodies: &mut Bodies, islands: &mut Islands, dt: f32, gravity: Vec3) -> bool {
    for &id in &bodies.awake {
        let m = &mut bodies.meta[id];
        // The check is on the step's displacement, not the reported velocity: a 100:1 stack whose top reported
        // 0.66 stud/s of creep moved 1e-3 stud per step and slept (spec §12.6).
        let moved = (bodies.pos[id] - m.start).length() / dt;
        let turned = (bodies.rot[id] * m.start_rot.conjugate()).normalize().to_axis_angle().1;
        let turned = turned.min(std::f32::consts::TAU - turned) / dt;
        let free_rest = gravity == Vec3::ZERO;
        let rest = !m.held && (m.contact || m.constrained || free_rest) && moved <= SLEEP_LINEAR && turned <= SLEEP_ANGULAR;
        m.quiet = if rest { m.quiet + dt } else { 0.0 };
        let root = islands.root(id);
        islands.quiet[root] &= m.quiet >= SLEEP_TIME;
    }
    sleep.put_quiet_islands_to_sleep(bodies, islands, true)
}
