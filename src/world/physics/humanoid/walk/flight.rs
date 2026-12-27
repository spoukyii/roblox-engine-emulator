//! A rider the whole-frame step takes uses its free flight for one thing: the sweep of the first tick, which shows that nothing else
//! is near. A sweep around that flight shows the same, so the flight itself waits here and is flown only when the frame turns out to
//! need it: before the first ordinary gather, with the same inputs (`R_ENGINE_WALK_FLIGHT=0` flies every one at once).
use glam::{Quat, Vec3};
use crate::{State, world::gravity};
use super::{Bodies, BodyId, RUNNING};
use gravity::{Body, Input, Motion};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::humanoid::walk::flight::in_kinds;
use in_kinds::{MOVING, TURN};
#[doc(hidden)]
pub use in_kinds::{Waiting, fly};

#[doc(hidden)]
pub struct Flights {
    #[doc(hidden)]
    pub enabled: bool,
    #[doc(hidden)]
    pub riders: Vec<bool>,
    #[doc(hidden)]
    pub waiting: Vec<Waiting>,
}

impl Flights {
    pub fn new() -> Self {
        let enabled = crate::env_track::var(crate::env_track::Key::R_ENGINE_WALK_FLIGHT).as_deref() != Some("0");
        Self { enabled, riders: Vec::new(), waiting: Vec::new() }
    }

    /// Before a frame's first prepare: the bodies whose flights may wait. `open`: the whole-frame step will look at this frame.
    pub fn expect(&mut self, state: &State, b: &Bodies, open: bool) {
        self.riders.clear();
        let Some(handle) = state.humanoids.control.as_ref().filter(|_| open && self.enabled) else { return };
        let controls = handle.borrow();
        if !controls.walkers.enabled || controls.steady.ordinary_rows() || controls.translation.enabled
            || controls.activity.awake.len() != b.awake.len() { return; }
        self.riders.resize(b.meta.len(), false);
        for r in &controls.rigs {
            if r.drive.state == RUNNING && r.drive.walk.scaled() != Vec3::ZERO
                && let Some(i) = r.binding.body.filter(|&i| i < b.meta.len()) { self.riders[i] = true; }
        }
    }

    pub fn rides(&self, id: BodyId) -> bool { self.riders.get(id).copied().unwrap_or(false) }

    /// Leaves the flight of `id` for later: a motion whose sweep holds it, and the velocities the flight starts from. None: fly it now.
    /// `span`: the frame's length and the length of its ticks, in seconds.
    pub fn wait(&mut self, (id, body): (BodyId, Body), input: Input, radius: f32, intervals: [(usize, usize); 2], span: [f32; 2], g: Vec3)
        -> Option<(Motion, Vec3, Vec3)> {
        let v = input.linear;
        if g.y > 0.0 || v.length_squared() < MOVING * MOVING { return None; }
        let (inverse, momentum) = gravity::flight_momentum(&body, input.spin)?;
        // The turn keeps its momentum, so its spin stays below the inverse inertia's norm times it. The thousandth is for rounding.
        // A rise is added as if it were turn: the sweep grows by twice it, and below the start only the fall counts.
        let norm = (inverse.x_axis.length_squared() + inverse.y_axis.length_squared() + inverse.z_axis.length_squared()).sqrt();
        let spin = norm * momentum.length() * 1.001 + 2.0 * v.y.max(0.0) / radius;
        // (one step over the whole frame falls furthest)
        let dt = span[0].max(span[1]);
        let moved = (v + g * dt) * dt;
        let held = spin * dt <= TURN && moved.is_finite();
        if !held { return None; }
        self.waiting.push(Waiting { id, body, intervals });
        let bound = Motion { linear: v, omega: Vec3::X * spin, moved, single_pose: None, turn: Quat::IDENTITY, centre: None };
        Some((bound, v, inverse * momentum))
    }

    /// The frame took every rider whole.
    pub fn discard(&mut self) { self.waiting.clear(); }

    /// The flights that waited, as prepare flies them.
    pub fn fly(&mut self, b: &mut Bodies, g: Vec3) {
        for w in self.waiting.drain(..) {
            let m = &mut b.meta[w.id];
            let input = Input { linear: m.last_linear, spin: m.last_spin, first: m.first, ..Input::default() };
            let prediction = fly(input, w.body, w.intervals, g);
            debug_assert_eq!(b.velocity.spin[w.id].to_array().map(f32::to_bits), prediction.2.to_array().map(f32::to_bits));
            (m.predicted, b.velocity.linear[w.id], b.velocity.spin[w.id]) = prediction;
        }
    }
}
