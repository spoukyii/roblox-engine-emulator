use super::rows::Clock;
mod peers;
pub use peers::Samples;

/// The linear speed grade of an independently driven assembly. Keep it across callbacks so
/// a reversal near the target does not immediately cancel a promotion.
#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct DrivenRate {
    #[doc(hidden)]
    pub ceiling: Option<usize>,
    /// All solid rows touching this body share the point-contact solve.
    #[doc(hidden)]
    pub coupled: bool,
    /// An anchored rail can participate in the same solve as a load it pushes.
    #[doc(hidden)]
    pub slider: bool,
    /// Touching shapes at this solver start, for a sphere swept past
    /// several candidates. Two or more need the coupled solver.
    #[doc(hidden)]
    pub contacts: u8,
    /// Pose at the start of the last physical interval in this callback.
    #[doc(hidden)]
    pub origin: (glam::Vec3, glam::Quat),
    /// A large positional correction can request a fine start even at low speed.
    #[doc(hidden)]
    pub promote: bool,
    /// A coarse partner of a promoted body can keep updating its spatial
    /// cell at the borrowed rate while coasting on its own clock.
    #[doc(hidden)]
    pub proxy_stride: u8,
    /// Duration of a coarse pose interrupted by a new mobile contact,
    /// in world ticks. Only valid for its first shared start.
    #[doc(hidden)]
    pub interrupted_width: u8,
    stride: usize,
    next_tick: usize,
    hold_until: usize,
    birth_boundary: Option<usize>,
}

impl DrivenRate {
    pub fn continuing(self, tick: usize) -> bool {
        self.stride != 0 && self.next_tick == tick
    }

    pub fn clock(&self, mut clock: Clock) -> Clock {
        if self.ceiling.is_some_and(|limit| limit > 0) && let Some(change) = &mut clock.rate_change
            && self.birth_boundary == Some(change.tick) {
            // The first step was fine. A driven body can join its half-step grid
            // before a slow free body reaches its first coarse boundary.
            change.before = clock.stride;
        }
        clock
    }

    pub fn select(&mut self, clock: Clock, tick: usize, cold: bool, want: usize, limit: usize) -> usize {
        self.interrupted_width = 0;
        let want = if std::mem::take(&mut self.promote) { 1 } else { want };
        let phase = clock.rate_change.map_or(0, |change| change.tick);
        if cold {
            self.stride = 1;
            self.hold_until = 0;
            self.proxy_stride = 0;
            self.birth_boundary = clock.rate_change.map(|change| change.tick);
        } else {
            if !self.continuing(tick) {
                self.stride = clock.stride;
                self.hold_until = 0;
                self.proxy_stride = 0;
            }
            let want = want.min(limit);
            if tick.wrapping_sub(phase).is_multiple_of(want) && (want <= self.stride || tick >= self.hold_until) {
                if want != self.stride { self.proxy_stride = 0; }
                if want < self.stride { self.hold_until = tick.saturating_add(60); }
                self.stride = want;
            }
        }
        self.next_tick = tick.wrapping_add(1);
        self.stride = self.stride.min(limit);
        self.stride
    }
}

/// The free predictor runs before contact and drive rows are known. An
/// interrupted prediction loses its samples, but keeps its storage for
/// the next callback. Vertical and free histories are mutually exclusive.
#[derive(Default)]
#[doc(hidden)]
pub struct Activity(Option<Box<History>>);

#[derive(Default)]
enum History {
    #[default]
    Idle,
    Fall(Vertical),
    Coast(FreeRest),
}

impl Activity {
    pub fn clear(&mut self) {
        if let Some(h) = &mut self.0 { **h = History::Idle; }
    }

    pub fn vertical(&self) -> Option<&Vertical> {
        if let History::Fall(h) = self.0.as_deref()? { Some(h) } else { None }
    }

    pub fn vertical_mut(&mut self) -> Option<&mut Vertical> {
        if let History::Fall(h) = self.0.as_deref_mut()? { Some(h) } else { None }
    }

    pub fn free(&self) -> Option<&FreeRest> {
        if let History::Coast(h) = self.0.as_deref()? { Some(h) } else { None }
    }

    pub fn free_mut(&mut self) -> Option<&mut FreeRest> {
        if let History::Coast(h) = self.0.as_deref_mut()? { Some(h) } else { None }
    }

    pub fn fall(&mut self, reset: bool) {
        if let Some(h) = self.vertical_mut() && !reset {
            h.free = h.solved;
        } else {
            **self.0.get_or_insert_with(Default::default) = History::Fall(Vertical::default());
        }
    }

    pub fn coast(&mut self, wrote: bool, first: usize, position: glam::Vec3, rotation: glam::Quat, radius: f32) {
        if let Some(h) = self.free_mut() {
            if wrote { h.ready = None; }
        } else {
            **self.0.get_or_insert_with(Default::default) = History::Coast(FreeRest::new(first, position, rotation, radius));
        }
    }
}

/// Pose history of an unsupported body in zero gravity. The engine samples
/// every eight simulation ticks even when the script callback rate varies.
#[doc(hidden)]
pub struct FreeRest {
    first: usize,
    positions: [glam::Vec3; 2],
    mean: glam::Quat,
    radius: f32,
    angular: f32,
    activity: f32,
    /// Last physical start integrated before entering sleep.
    #[doc(hidden)]
    pub ready: Option<usize>,
}

impl FreeRest {
    pub fn new(first: usize, position: glam::Vec3, mean: glam::Quat, radius: f32) -> Self {
        Self { first, positions: [position; 2], mean, radius, angular: 0.0, activity: 0.0, ready: None }
    }

    pub fn observe(&mut self, tick: usize, width: usize, position: glam::Vec3, rotation: glam::Quat) {
        let age = tick - self.first;
        if age / 8 != (age + width) / 8 {
            let [a, b] = self.positions;
            let centre = (a + b + position) * (1.0 / 3.0);
            let dist = |p: glam::Vec3| (p - centre).length_squared();
            let linear = dist(a).max(dist(b)).max(dist(position));
            self.positions = [b, position];

            // The lag of the mean orientation lets a launch at 0.27 rad/s
            // settle while a faster spin decaying through 0.27 stays awake.
            self.mean = self.mean.slerp(rotation, 0.2).normalize();
            let delta = self.mean.conjugate() * rotation;
            let angle = 2.0 * glam::Vec3::new(delta.x, delta.y, delta.z).length().atan2(delta.w.abs());
            self.angular = 0.8 * self.angular + 0.16 * (self.radius * angle).powi(2);
            self.activity = linear * (14.0_f32 / 3.0).powi(2) + self.angular;
        }
        if age >= 119 && self.activity < 0.05 * 0.05 { self.ready = Some(tick); }
    }
}

/// A vertical flight is predicted before we know whether it has hit a
/// support. Only one path owns the history at publication. Keep this data
/// off the hot assembly record for bodies that need the coupled solver.
#[derive(Default)]
#[doc(hidden)]
pub struct Vertical {
    #[doc(hidden)]
    pub free: Rest,
    #[doc(hidden)]
    pub solved: Rest,
}

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Rest {
    first: usize,
    last_change: usize,
    width: usize,
    acceleration: f32,
    peak: f32,
    previous: [f32; 2],
    spread: f32,
    /// Tick, height and residual speed at the transition to rest.
    #[doc(hidden)]
    pub resting: Option<(usize, f32, f32)>,
}

impl Rest {
    #[doc(hidden)]
    pub fn observe(&mut self, tick: usize, width: usize, before: f32, after: f32, y: f32, falling: bool, contact: bool) {
        if self.resting.is_some() { return; }
        if self.width == 0 {
            self.first = tick;
            self.previous = [y; 2];
        }
        if self.width != width {
            self.last_change = tick;
            self.width = width;
        }
        // The filter measures velocity changes per solver start, not per
        // callback. A seemingly still ball can alternate between two loads.
        self.acceleration = 0.9 * self.acceleration + 0.1 * (after - before);
        let a = self.acceleration.abs();
        self.peak = if tick.is_multiple_of(4) { a } else { self.peak.max(a) };
        let age = tick - self.first;
        if age / 8 != (age + width) / 8 {
            let [a, b] = self.previous;
            let mean = (y + a + b) * (1.0 / 3.0);
            self.spread = (y - mean).abs().max((a - mean).abs()).max((b - mean).abs());
            self.previous = [b, y];
        }
        if (contact || !falling) && age >= 119 && self.peak <= 0.001 * width as f32 && self.spread * (14.0 / 3.0) < 0.05 {
            // A loaded support quiet from birth retires at the end of its first
            // eligible interval. Studio at g=24 and 196.2 reports zero on
            // ticks 125, 124, 127, 126 for the four starting phases.
            // Once warm, a drop can settle partway through the interval.
            let recent = tick - self.last_change.max(self.first + 119) < 16;
            let delay = if contact && age < 119 + width { width } else { 1 + usize::from(recent) };
            self.resting = Some((tick + delay, y, after));
        }
    }
}

