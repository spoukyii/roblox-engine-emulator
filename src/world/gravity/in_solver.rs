//! What the crate `solver` has of `world::gravity`, which itself is in `motion`

use glam::Mat3;
use glam::Quat;
use glam::Vec3;

/// An assembly's mass, centre of mass and inertia about it (world axes).
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Body {
    #[doc(hidden)]
    pub mass: f32,
    #[doc(hidden)]
    pub centre: Vec3,
    #[doc(hidden)]
    pub inertia: Mat3,
}

/// A body's moment falls with the fifth power of its linear size. The paired
/// 0.2-stud cylinder impulse at density 2.872 still produces finite spin.
#[doc(hidden)]
pub fn finite_inverse_inertia(inertia: Mat3) -> Option<Mat3> {
    let det = inertia.determinant();
    if det.is_normal() && det > 0.0 {
        let inverse = inertia.inverse();
        if inverse.is_finite() { return Some(inverse); }
    }
    // The determinant can leave binary32's range while the inverse still fits.
    let wide = inertia.as_dmat3();
    let det = wide.determinant();
    if !det.is_finite() || det <= 0.0 { return None; }
    let inverse = wide.inverse().as_mat3();
    inverse.is_finite().then_some(inverse)
}

#[doc(hidden)]
pub type LocalMass = (f32, Mat3, Vec3);

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Motion {
    #[doc(hidden)]
    pub linear: Vec3,
    #[doc(hidden)]
    pub omega: Vec3,
    #[doc(hidden)]
    pub moved: Vec3,
    /// Absolute origin, and the integrated basis for a spinning single part.
    #[doc(hidden)]
    pub single_pose: Option<(Vec3, Option<Mat3>)>,
    #[doc(hidden)]
    pub turn: Quat,
    #[doc(hidden)]
    pub centre: Option<Vec3>,
}

/// Previous physical pose, retained if a faster step starts before its end.
#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct FlightDrift {
    #[doc(hidden)]
    pub start: Vec3,
    /// An isolated body's integrated orientation can be interpolated too.
    #[doc(hidden)]
    pub rotation: Option<Quat>,
    #[doc(hidden)]
    pub dt: f32,
}

#[inline]
#[doc(hidden)]
pub fn gravity_delta(g: Vec3, dt: f32, mass: Option<(f32, f32)>) -> Vec3 {
    match mass {
        Some((mass, inverse)) => (g * mass) * dt * inverse,
        None => g * dt,
    }
}

/// A free part advances its stored axes in double precision, then rounds
/// after one polar iteration. The sleep-free spin traces resolve both the
/// small-angle polynomial and the rounding after every physical start.
#[doc(hidden)]
pub fn turn_basis(basis: Mat3, omega: Vec3, dt: f32) -> Mat3 {
    let step = omega.as_dvec3() * f64::from(dt);
    let t = step.length_squared();
    let (u, v) = if t <= 0.0001 {
        (1.0, 0.0)
    } else if t < 0.09 {
        (1.0 - t / 6.0, 0.5 - t / 24.0)
    } else {
        let a = t.sqrt();
        (a.sin() / a, (1.0 - a.cos()) / t)
    };
    let advance = |axis: Vec3| {
        let r = axis.as_dvec3();
        let cross = step.cross(r);
        r + cross * u + step.cross(cross) * v
    };
    let b = glam::DMat3::from_cols(advance(basis.x_axis), advance(basis.y_axis), advance(basis.z_axis));
    (b * (glam::DMat3::IDENTITY * 3.0 - b.transpose() * b) * 0.5).as_mat3()
}

/// The small-turn branches use the direction of the truncated sine and
/// cosine. Studio 0.751.1605 brackets the cutovers at 0.01 and 0.3 radians.
/// Build the half-angle quaternion from (sin(theta), 1 + cos(theta)).
#[doc(hidden)]
pub fn physical_turn(step: Vec3) -> Quat {
    let a2 = step.length_squared();
    if a2 == 0.0 { return Quat::IDENTITY; }
    if a2 >= 0.3 * 0.3 { return Quat::from_scaled_axis(step); }
    let (sinc, cosine) = if a2 <= 0.01 * 0.01 {
        (1.0, 1.0)
    } else {
        (1.0 - a2 / 6.0, 1.0 - a2 * (0.5 - a2 / 24.0))
    };
    let axis = step * sinc;
    let w = cosine + (cosine * cosine + axis.length_squared()).sqrt();
    Quat::from_xyzw(axis.x, axis.y, axis.z, w).normalize()
}

/// Use the implicit turn when the precession over one step is measurable.
/// Walkers hand this case back to the full integrator.
#[doc(hidden)]
pub const TRAPEZOID: f32 = 1e-12;

/// Integrate a free body's spin in its principal frame. Keep the momentum
/// fixed during the turn. The velocity and the pose must use the same end
/// orientation. Rounding the intermediate world tensor adds energy at each
/// step. Very thin bodies at high angular speeds use the Newton solve below.
#[doc(hidden)]
pub fn principal_turn(axes: Mat3, moments: Vec3, spin: Vec3, dt: f32) -> Option<(Quat, Vec3)> {
    let orientation = Quat::from_mat3(&axes).as_dquat().normalize();
    let start = orientation.conjugate() * spin.as_dvec3();
    let moments = moments.as_dvec3();
    let momentum = moments * start;
    if start.cross(momentum).length_squared() == 0.0 {
        return Some((physical_turn(spin * dt), spin));
    }
    let mut end = start;
    let half_dt = 0.5 * f64::from(dt);
    for _ in 0..10 {
        let turn = glam::DQuat::from_scaled_axis((start + end) * half_dt);
        let next = turn * ((turn.conjugate() * momentum) / moments);
        if (next - end).length_squared() < 1e-20 {
            let delta = orientation * turn * orientation.conjugate();
            return Some((delta.as_quat(), (orientation * next).as_vec3()));
        }
        end = next;
    }
    None
}

#[doc(hidden)]
pub fn momentum_turn(spin: Vec3, momentum: Vec3, inverse: Mat3, dt: f32, explicit: Quat) -> Quat {
    let deflection = inverse * spin.cross(momentum) * (0.5 * dt * dt);
    if deflection.length_squared() > TRAPEZOID {
        trapezoidal_turn(spin, momentum, inverse, dt, explicit)
    } else { explicit }
}

fn cross_matrix(v: Vec3) -> Mat3 {
    Mat3::from_cols(Vec3::new(0.0, v.z, -v.y), Vec3::new(-v.z, 0.0, v.x), Vec3::new(v.y, -v.x, 0.0))
}

/// Solve v = dt * (spin + end_spin(v)) / 2 at fixed world angular momentum.
/// In the two seed-108 wedge takes this removed most of the orientation error on all 29 held-out steps.
fn trapezoidal_turn(spin: Vec3, momentum: Vec3, inverse: Mat3, dt: f32, explicit: Quat) -> Quat {
    const CORRECTIONS: usize = 2;
    let half_dt = 0.5 * dt;
    let end_spin = explicit * (inverse * (explicit.conjugate() * momentum));
    let mut v = (spin + end_spin) * half_dt;
    let mut best = explicit;
    let mut best_error = (v - spin * dt).length_squared();
    let momentum_cross = cross_matrix(momentum);
    for iteration in 0..=CORRECTIONS {
        let turn = Quat::from_scaled_axis(v);
        let rotation = Mat3::from_quat(turn);
        let end_inverse = rotation * inverse * rotation.transpose();
        let end_spin = end_inverse * momentum;
        let residual = v - (spin + end_spin) * half_dt;
        let error = residual.length_squared();
        if error < best_error {
            best = turn;
            best_error = error;
        }
        let angle2 = v.length_squared();
        if iteration == CORRECTIONS || !error.is_finite() || error <= 1e-12 * (1.0 + angle2) { break; }

        // The left Jacobian of exp(v) converts an increment of v to a world-space infinitesimal rotation.
        let (a, b) = if angle2 < 0.0001 {
            (0.5 - angle2 / 24.0, 1.0 / 6.0 - angle2 / 120.0)
        } else {
            let angle = angle2.sqrt();
            let (sin, cos) = angle.sin_cos();
            ((1.0 - cos) / angle2, (angle - sin) / (angle2 * angle))
        };
        let cross = cross_matrix(v);
        let left = Mat3::IDENTITY + cross * a + (cross * cross) * b;
        let derivative = Mat3::IDENTITY - ((end_inverse * momentum_cross - cross_matrix(end_spin)) * left) * half_dt;
        let det = derivative.determinant();
        if !det.is_finite() || det.abs() < 1e-8 { break; }
        let next = v - derivative.inverse() * residual;
        if !next.is_finite() { break; }
        v = next;
    }
    best
}
