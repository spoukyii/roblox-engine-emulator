//! The linear solves inside each Newton step, chosen by island size as Roblox's solver trace names them
//! (Studio 0.749, spec/nextgen-solver.md §2): a direct solve per body (`Direct_BlockDiagonal`), a direct solve of the
//! coupled pair (`Direct_TwoBody`), and diagonally preconditioned conjugate residuals over the whole island for three or
//! more bodies (`Iterative_PCR`, `Iterative_PCR_SIMD`), stopping at relative 0.01 or absolute 0.001.

/// Solve the symmetric positive definite `a` x = b in place (b becomes x) by Cholesky. `n` is the order, `a` row-major.
/// Returns false when the matrix is not positive definite; b is then left as it was.
pub(super) fn cholesky(a: &mut [f64], b: &mut [f64], n: usize) -> bool {
    debug_assert!(a.len() >= n * n && b.len() >= n);
    for j in 0..n {
        let mut d = a[j * n + j];
        for k in 0..j { d -= a[j * n + k] * a[j * n + k]; }
        if d <= 0.0 || !d.is_finite() { return false; }
        let d = d.sqrt();
        a[j * n + j] = d;
        for i in j + 1..n {
            let mut s = a[i * n + j];
            for k in 0..j { s -= a[i * n + k] * a[j * n + k]; }
            a[i * n + j] = s / d;
        }
    }
    for i in 0..n {
        let mut s = b[i];
        for k in 0..i { s -= a[i * n + k] * b[k]; }
        b[i] = s / a[i * n + i];
    }
    for i in (0..n).rev() {
        let mut s = b[i];
        for k in i + 1..n { s -= a[k * n + i] * b[k]; }
        b[i] = s / a[i * n + i];
    }
    true
}

/// Scratch for the preconditioned conjugate residual method, reused across steps.
#[derive(Default)]
pub(super) struct Pcr {
    z: Vec<f64>,
    p: Vec<f64>,
    ap: Vec<f64>,
    az: Vec<f64>,
    mz: Vec<f64>,
}

/// When PCR stops: the preconditioned residual at `relative` of its start or `absolute`, or after `cap` iterations.
#[derive(Clone, Copy)]
pub(super) struct Stop {
    pub relative: f64,
    pub absolute: f64,
    pub cap: usize,
}

pub(super) struct PcrResult {
    pub iterations: usize,
    pub residual: f64,
}

impl Pcr {
    /// Solve A x = b with x starting at zero, A given by `apply(x, y)` (y = A x) and its inverse diagonal `inv_diag`.
    /// Stops when the preconditioned residual norm falls to `relative` of its start or to `absolute`, or after `cap`
    /// iterations, with at least one.
    pub fn solve(&mut self, n: usize, b: &[f64], inv_diag: &[f64], x: &mut [f64], stop: Stop, mut apply: impl FnMut(&[f64], &mut [f64])) -> PcrResult {
        let Stop { relative, absolute, cap } = stop;
        for v in [&mut self.z, &mut self.p, &mut self.ap, &mut self.az, &mut self.mz] {
            if v.len() < n {
                v.resize(n, 0.0);
            }
        }
        let z = &mut self.z[..n];
        let p = &mut self.p[..n];
        let ap = &mut self.ap[..n];
        let az = &mut self.az[..n];
        let mz = &mut self.mz[..n];
        let b = &b[..n];
        let inv_diag = &inv_diag[..n];
        let x = &mut x[..n];
        x.fill(0.0);
        // Roblox's stop rule (NEXTGEN-MEASURE, all 2,114 logged Newton solves of six chains): the preconditioned residual
        // ‖D⁻¹r‖₂ at 0.01 of its start or 0.001, after at least one iteration.
        let mut start_sq = 0.0f64;
        for i in 0..n {
            let zi = b[i] * inv_diag[i];
            z[i] = zi;
            start_sq += zi * zi;
        }
        let start = start_sq.sqrt();
        let goal = (relative * start).max(absolute);
        if start == 0.0 || !start.is_finite() { return PcrResult { iterations: 0, residual: start }; }
        apply(z, az);
        p.copy_from_slice(z);
        ap.copy_from_slice(az);
        let mut rz = dot(z, az);
        let mut residual = start;
        let mut iterations = 0;
        #[cfg(target_arch = "x86_64")]
        let use_avx2 = n >= 8 && std::arch::is_x86_feature_detected!("avx2");
        let chunks = n / 4;
        while iterations < cap {
            iterations += 1;
            // Fused mz = ap * inv_diag and 4-way dot(ap, mz) preserving exact `dot` accumulation order.
            let denominator = {
                #[cfg(target_arch = "x86_64")]
                if use_avx2 {
                    // Safety: AVX2 runtime detection succeeded and all slices have length `n`.
                    unsafe { pcr_mz_dot_avx2(ap, inv_diag, mz) }
                } else {
                    pcr_mz_dot_scalar(ap, inv_diag, mz, chunks)
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    pcr_mz_dot_scalar(ap, inv_diag, mz, chunks)
                }
            };
            if denominator <= 0.0 || !denominator.is_finite() { break; }
            let alpha = rz / denominator;
            let res_sq = {
                #[cfg(target_arch = "x86_64")]
                if use_avx2 {
                    // Safety: AVX2 runtime detection succeeded and all slices have length `n`.
                    unsafe { pcr_update_xz_avx2(x, z, p, mz, alpha) }
                } else {
                    pcr_update_xz_scalar(x, z, p, mz, alpha)
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    pcr_update_xz_scalar(x, z, p, mz, alpha)
                }
            };
            residual = res_sq.sqrt();
            if residual <= goal { break; }
            apply(z, az);
            let next = dot(z, az);
            if rz == 0.0 || rz.is_nan() { break; }
            let beta = next / rz;
            rz = next;
            #[cfg(target_arch = "x86_64")]
            if use_avx2 {
                // Safety: AVX2 runtime detection succeeded and all slices have length `n`.
                unsafe { pcr_update_pap_avx2(p, ap, z, az, beta); }
            } else {
                pcr_update_pap_scalar(p, ap, z, az, beta);
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                pcr_update_pap_scalar(p, ap, z, az, beta);
            }
        }
        PcrResult { iterations, residual }
    }
}

#[inline]
fn pcr_mz_dot_scalar(ap: &[f64], inv_diag: &[f64], mz: &mut [f64], chunks: usize) -> f64 {
    let n = ap.len();
    let mut s = [0.0f64; 4];
    for c in 0..chunks {
        let base = 4 * c;
        for l in 0..4 {
            let a = ap[base + l];
            let m = a * inv_diag[base + l];
            mz[base + l] = m;
            s[l] += a * m;
        }
    }
    let mut denominator = (s[0] + s[1]) + (s[2] + s[3]);
    for i in 4 * chunks..n {
        let a = ap[i];
        let m = a * inv_diag[i];
        mz[i] = m;
        denominator += a * m;
    }
    denominator
}

#[inline]
fn pcr_update_xz_scalar(x: &mut [f64], z: &mut [f64], p: &[f64], mz: &[f64], alpha: f64) -> f64 {
    let mut res_sq = 0.0f64;
    for i in 0..x.len() {
        x[i] += alpha * p[i];
        let zi = z[i] - alpha * mz[i];
        z[i] = zi;
        res_sq += zi * zi;
    }
    res_sq
}

#[inline]
fn pcr_update_pap_scalar(p: &mut [f64], ap: &mut [f64], z: &[f64], az: &[f64], beta: f64) {
    for i in 0..p.len() {
        p[i] = z[i] + beta * p[i];
        ap[i] = az[i] + beta * ap[i];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pcr_mz_dot_avx2(ap: &[f64], inv_diag: &[f64], mz: &mut [f64]) -> f64 {
    use std::arch::x86_64::*;
    let n = ap.len();
    let chunks = n / 4;
    let mut acc = _mm256_setzero_pd();
    let app = ap.as_ptr();
    let idp = inv_diag.as_ptr();
    let mzp = mz.as_mut_ptr();
    for c in 0..chunks {
        let base = 4 * c;
        let va = unsafe { _mm256_loadu_pd(app.add(base)) };
        let vd = unsafe { _mm256_loadu_pd(idp.add(base)) };
        let vm = _mm256_mul_pd(va, vd);
        unsafe { _mm256_storeu_pd(mzp.add(base), vm); }
        acc = _mm256_add_pd(acc, _mm256_mul_pd(va, vm));
    }
    let lo = _mm256_castpd256_pd128(acc);
    let hi = _mm256_extractf128_pd::<1>(acc);
    let s0 = _mm_cvtsd_f64(lo);
    let s1 = _mm_cvtsd_f64(_mm_unpackhi_pd(lo, lo));
    let s2 = _mm_cvtsd_f64(hi);
    let s3 = _mm_cvtsd_f64(_mm_unpackhi_pd(hi, hi));
    let mut total = (s0 + s1) + (s2 + s3);
    for i in 4 * chunks..n {
        let a = ap[i];
        let m = a * inv_diag[i];
        mz[i] = m;
        total += a * m;
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pcr_update_xz_avx2(x: &mut [f64], z: &mut [f64], p: &[f64], mz: &[f64], alpha: f64) -> f64 {
    use std::arch::x86_64::*;
    let n = x.len();
    let chunks = n / 4;
    let va = _mm256_set1_pd(alpha);
    let xp = x.as_mut_ptr();
    let zp = z.as_mut_ptr();
    let pp = p.as_ptr();
    let mzp = mz.as_ptr();
    let mut res_sq = 0.0f64;
    for c in 0..chunks {
        let base = 4 * c;
        unsafe {
            let vx = _mm256_add_pd(_mm256_loadu_pd(xp.add(base)), _mm256_mul_pd(va, _mm256_loadu_pd(pp.add(base))));
            _mm256_storeu_pd(xp.add(base), vx);
            let vz = _mm256_sub_pd(_mm256_loadu_pd(zp.add(base)), _mm256_mul_pd(va, _mm256_loadu_pd(mzp.add(base))));
            _mm256_storeu_pd(zp.add(base), vz);
            let sq = _mm256_mul_pd(vz, vz);
            let lo = _mm256_castpd256_pd128(sq);
            let hi = _mm256_extractf128_pd::<1>(sq);
            res_sq = (((res_sq + _mm_cvtsd_f64(lo)) + _mm_cvtsd_f64(_mm_unpackhi_pd(lo, lo))) + _mm_cvtsd_f64(hi))
                + _mm_cvtsd_f64(_mm_unpackhi_pd(hi, hi));
        }
    }
    for i in 4 * chunks..n {
        x[i] += alpha * p[i];
        let zi = z[i] - alpha * mz[i];
        z[i] = zi;
        res_sq += zi * zi;
    }
    res_sq
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pcr_update_pap_avx2(p: &mut [f64], ap: &mut [f64], z: &[f64], az: &[f64], beta: f64) {
    use std::arch::x86_64::*;
    let n = p.len();
    let chunks = n / 4;
    let vb = _mm256_set1_pd(beta);
    let pp = p.as_mut_ptr();
    let app = ap.as_mut_ptr();
    let zp = z.as_ptr();
    let azp = az.as_ptr();
    for c in 0..chunks {
        let base = 4 * c;
        unsafe {
            let vp = _mm256_add_pd(_mm256_loadu_pd(zp.add(base)), _mm256_mul_pd(vb, _mm256_loadu_pd(pp.add(base))));
            _mm256_storeu_pd(pp.add(base), vp);
            let vap = _mm256_add_pd(_mm256_loadu_pd(azp.add(base)), _mm256_mul_pd(vb, _mm256_loadu_pd(app.add(base))));
            _mm256_storeu_pd(app.add(base), vap);
        }
    }
    for i in 4 * chunks..n {
        p[i] = z[i] + beta * p[i];
        ap[i] = az[i] + beta * ap[i];
    }
}

#[inline]
fn dot(a: &[f64], b: &[f64]) -> f64 {
    #[cfg(target_arch = "x86_64")]
    if a.len() >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        // Safety: AVX2 runtime detection succeeded and lengths match.
        return unsafe { dot_avx2(a, b) };
    }
    let mut s = [0.0f64; 4];
    let chunks = a.len() / 4;
    for c in 0..chunks {
        let base = 4 * c;
        s[0] += a[base] * b[base];
        s[1] += a[base + 1] * b[base + 1];
        s[2] += a[base + 2] * b[base + 2];
        s[3] += a[base + 3] * b[base + 3];
    }
    let mut total = (s[0] + s[1]) + (s[2] + s[3]);
    for i in 4 * chunks..a.len() { total += a[i] * b[i]; }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_avx2(a: &[f64], b: &[f64]) -> f64 {
    use std::arch::x86_64::*;
    let n = a.len().min(b.len());
    let chunks = n / 4;
    let mut acc = _mm256_setzero_pd();
    let ap = a.as_ptr();
    let bp = b.as_ptr();
    for c in 0..chunks {
        let base = 4 * c;
        let va = unsafe { _mm256_loadu_pd(ap.add(base)) };
        let vb = unsafe { _mm256_loadu_pd(bp.add(base)) };
        acc = _mm256_add_pd(acc, _mm256_mul_pd(va, vb));
    }
    let lo = _mm256_castpd256_pd128(acc);
    let hi = _mm256_extractf128_pd::<1>(acc);
    let s0 = _mm_cvtsd_f64(lo);
    let s1 = _mm_cvtsd_f64(_mm_unpackhi_pd(lo, lo));
    let s2 = _mm_cvtsd_f64(hi);
    let s3 = _mm_cvtsd_f64(_mm_unpackhi_pd(hi, hi));
    let mut total = (s0 + s1) + (s2 + s3);
    for i in 4 * chunks..n {
        total += a[i] * b[i];
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nextgen_cholesky_and_pcr_solve_the_same_spd_system() {
        // A tridiagonal chain with a stiff coupling, as a hanging joint chain gives.
        let n = 12;
        let mut a = vec![0.0; n * n];
        for i in 0..n {
            a[i * n + i] = 2.0 + 1000.0 * if i + 1 < n { 1.0 } else { 0.0 } + if i > 0 { 1000.0 } else { 0.0 };
            if i + 1 < n { a[i * n + i + 1] = -1000.0; a[(i + 1) * n + i] = -1000.0; }
        }
        let b: Vec<f64> = (0..n).map(|i| (i as f64 * 0.37).sin()).collect();
        let mut dense = a.clone();
        let mut x = b.clone();
        assert!(cholesky(&mut dense, &mut x, n));
        let inv_diag: Vec<f64> = (0..n).map(|i| 1.0 / a[i * n + i]).collect();
        let mut y = vec![0.0; n];
        let result = Pcr::default().solve(n, &b, &inv_diag, &mut y, Stop { relative: 1e-12, absolute: 0.0, cap: 200 }, |v, out| {
            for i in 0..n { out[i] = (0..n).map(|k| a[i * n + k] * v[k]).sum(); }
        });
        assert!(result.iterations <= n + 1, "{} iterations", result.iterations);
        for i in 0..n { assert!((x[i] - y[i]).abs() <= 1e-9 * x[i].abs().max(1.0), "{i}: {} {}", x[i], y[i]); }
    }
}
