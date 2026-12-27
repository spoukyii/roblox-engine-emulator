use glam::Vec3;
use super::axes::Pair;
use super::super::rows::{Row, Step};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::movers::startup::in_kinds;
use in_kinds::sweep_count;
#[doc(hidden)]
pub use in_kinds::initial_gyro_increment;

// Studio velocity-first-steps and velocity-startup-cadence distinguish
// a new drive from a drive whose target changes on an old body. Each
// equation remembers how well its last three forces predicted its next.
#[derive(Clone, Copy)]
struct History {
    force: f32,
    difference: f32,
    second: f32,
    confidence: f32,
    relaxation: f32,
    retention: f32,
}

impl Default for History {
    fn default() -> Self {
        Self { force: 0.0, difference: 0.0, second: 0.0, confidence: 0.0, relaxation: 1.9, retention: 1.0 }
    }
}

impl History {
    fn observe(&mut self, force: f64) -> f64 {
        let predicted = self.force + self.difference + self.second;
        let raw = force as f32;
        let error = self.confidence * (raw - predicted).abs() / (raw.abs().max(predicted.abs()) + 1e-5);
        let blend = |current: f32, target: f32, rise: f32, fall: f32| {
            let alpha = if target > current { rise } else { fall };
            (1.0 - alpha) * current + alpha * target
        };
        let t = ((error - 0.01) / 0.99).clamp(0.0, 1.0);
        self.relaxation = blend(self.relaxation, (1.0 - t) * 1.5 + t * 0.75, 0.0001, 0.2);
        let t = ((error - 0.5) / 1.5).clamp(0.0, 1.0);
        self.retention = blend(self.retention, (1.0 - t) * 0.99 + t * 0.93, 0.0002, 0.01);
        let retained = force * f64::from(self.retention);
        let difference = retained as f32 - self.force;
        self.second = difference - self.difference;
        self.difference = difference;
        self.force = retained as f32;
        self.confidence += 0.1 * (1.0 - self.confidence);
        retained
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Startup {
    history: [History; 3],
    dt: f32,
    force: glam::DVec3,
}

impl Startup {
    pub fn apply(&mut self, step: &Step<'_>, pair: Pair, dt: f32, rows: &mut [Row], velocity_drive: bool) -> bool {
        let previous = std::mem::take(&mut self.force);
        if pair.reference.is_some() || rows.is_empty() || rows.len() > 3 { return false; }

        let body = pair.driven;
        let mut mass = Vec3::ZERO;
        let mut requested = Vec3::ZERO;
        let mut warm = Vec3::ZERO;
        let mut caps = Vec3::splat(f32::INFINITY);
        let mut current = Vec3::ZERO;
        for (i, row) in rows.iter().enumerate() {
            let j = row.jacobian[0];
            let axis = if j.angular == Vec3::ZERO {
                let inverse = step.inverse_mass(body.body) * j.linear.length_squared();
                if inverse <= 0.0 { return false; }
                mass[i] = inverse.recip();
                current[i] = body.linear.dot(j.linear);
                j.linear
            } else if j.linear == Vec3::ZERO {
                // A principal-axis torque gives an independent angular equation.
                let momentum = step.angular_impulse(body.body, j.angular);
                let length2 = j.angular.length_squared();
                if momentum.cross(j.angular).length_squared() > 1e-10 * momentum.length_squared() * length2 { return false; }
                mass[i] = momentum.dot(j.angular) / (length2 * length2);
                if mass[i] <= 0.0 { return false; }
                current[i] = body.spin.dot(j.angular);
                j.angular
            } else if velocity_drive && rows.len() == 1 {
                // In both 0.747 offset-plane-response takes, lineX and lineY start
                // with impulses -0.0040052 and +0.0019287 at the attachment.
                let inverse = step.inverse_mass(body.body) * j.linear.length_squared()
                    + j.angular.dot(step.inverse_inertia(body.body) * j.angular);
                if inverse <= 0.0 || !inverse.is_finite() { return false; }
                mass[i] = inverse.recip();
                current[i] = body.linear.dot(j.linear) + body.spin.dot(j.angular);
                j.linear
            } else { return false; };
            requested[i] = (row.target - current[i]) * mass[i];
            warm[i] = (previous.dot(axis.as_dvec3()) * f64::from(dt)) as f32;
            caps[i] = row.max_impulse;
        }
        if !requested.is_finite() || !warm.is_finite() { return false; }

        // At 240/120/60 Hz the first free endpoint reaches .878443/.935401/.981754
        // of a unit request. Solve the first projected sweep, then sum the
        // geometric tail of the remaining relaxed updates per equation.
        let omega = Vec3::from_array(self.history.map(|row| row.relaxation));
        let rho = (omega - Vec3::ONE) / 1.00001;
        let gain = omega / (omega + Vec3::splat(0.00001));
        let equilibrium = gain * requested;
        let count = sweep_count(dt);
        let sphere = rows[0].magnitude_axes > 1;
        self.dt = dt;
        // At a shared magnitude cap the direction depends on all external
        // loads, including impulses not yet applied (movers/loaded-platform).
        // Leave the vector projection to the coupled solver.
        if sphere && equilibrium.length_squared() >= caps.x * caps.x { return true; }
        let project = |value: Vec3| if sphere { value.clamp_length_max(caps.x) } else { value.clamp(-caps, caps) };
        let warm = project(warm);
        let trial = equilibrium + rho * (equilibrium - warm);
        let first = project(trial);
        let tail = Vec3::from_array(rho.to_array().map(|r| r.powi(count - 1)));
        let fraction = gain * (Vec3::ONE - rho * tail);
        let mut delivered = project(equilibrium - tail * (first - equilibrium));
        if sphere && first != trial && warm.cross(requested).length_squared() > 0.0 {
            // With a non-collinear warm impulse the disk/sphere can change the
            // direction as well as the magnitude on later projected iterations.
            delivered = first;
            for _ in 1..count { delivered = project(equilibrium + rho * (equilibrium - delivered)); }
        }
        for (i, row) in rows.iter_mut().enumerate() {
            if !sphere && equilibrium[i].abs() >= caps[i] { continue; }
            if first[i] == trial[i] && (!sphere || first == trial) {
                // This writes the equivalent compliance, so gravity and competing
                // rows still contribute through the velocity the solver actually sees.
                row.compliance = fraction[i].recip() - 1.0;
                row.target += warm[i] * (rho[i] * tail[i] / fraction[i]) / mass[i];
            } else {
                row.target = current[i] + delivered[i] / mass[i];
                row.compliance = 0.0;
            }
        }
        true
    }

    pub fn solved(&mut self, rows: &[Row]) {
        self.force = rows.iter().zip(&mut self.history).map(|(row, history)| {
            let j = row.jacobian[0];
            // Save force in world axes. The next solve can have a different
            // line direction or physical duration (line-startup-mirror).
            let axis = if j.linear != Vec3::ZERO { j.linear } else { j.angular };
            axis.as_dvec3() * history.observe(f64::from(row.impulse) / f64::from(self.dt))
        }).sum();
    }
}
