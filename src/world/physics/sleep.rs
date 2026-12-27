use glam::Vec3;
use crate::InstanceId;
use super::{body::{Bodies, BodyId}, events::Events, island::Islands};

#[doc(hidden)]
pub use r_engine_kinds::world::physics::sleep::in_kinds;
pub(crate) use in_kinds::LINEAR;
use in_kinds::{ACCELERATION, BALL_RIM, CONTACT_QUIET_TIME, FREE_QUIET_TIME, NONE, RIM, Support};

#[derive(Default)]
#[doc(hidden)]
pub struct Sleep {
    group: Vec<BodyId>,
    head: Vec<BodyId>,
    next: Vec<BodyId>,
    supports: Vec<Support>,
    #[doc(hidden)]
    pub changed: Vec<BodyId>,
}

const LEVEL_SLEEP_TICKS: usize = 125;
const STILL_TICKS: usize = 16;

// The final pose of a level support is the last solve before the quiet
// boundary, even if another physical start fits in that same callback.
#[doc(hidden)]
pub fn level_settled(quiet: f32, elapsed: usize) -> bool {
    (quiet * 240.0).round() as usize + elapsed >= LEVEL_SLEEP_TICKS
}

impl Sleep {
    pub fn reserve(&mut self, count: usize) {
        if self.group.len() < count {
            self.group.resize(count, NONE);
            self.head.resize(count, NONE);
            self.next.resize(count, NONE);
            self.supports.resize(count, Support::EMPTY);
            self.changed.reserve(count.saturating_sub(self.changed.len()));
        }
    }

    pub fn sleeping(&self, id: BodyId) -> bool { self.group[id] != NONE }

    /// Puts one awake assembly to sleep by itself.
    #[doc(hidden)]
    pub fn sleep_assembly(&mut self, bodies: &mut Bodies, id: BodyId) {
        debug_assert!(!self.sleeping(id));
        self.group[id] = id;
        self.head[id] = id;
        self.next[id] = NONE;
        self.changed.push(id);
        self.attach_rider(bodies, id);
        bodies.notice(id, super::rows::BodyChangeKind::Slept);
    }

    pub fn wake(&mut self, bodies: &mut Bodies, id: BodyId, events: &mut Events) -> bool {
        let root = self.group[id];
        bodies.meta[id].quiet = 0.0;
        let mut woke = root != NONE;
        if woke { self.release(bodies, root, false, None, events); }
        while self.supports[id].first != NONE {
            let rider = self.supports[id].first;
            let group = self.group[rider];
            debug_assert_ne!(group, NONE);
            self.release(bodies, group, false, None, events);
            woke = true;
        }
        woke
    }

    /// A contact edit starts a resting assembly immediately, even between
    /// two of its coarse starts. Leave a moving assembly on its own clock.
    pub fn wake_contact(&mut self, bodies: &mut Bodies, id: BodyId, events: &mut Events, tick: usize) -> bool {
        if !self.sleeping(id) { return false; }
        let first = self.changed.len();
        self.wake(bodies, id, events);
        for &other in &self.changed[first..] {
            bodies.meta[other].rate_change = super::rows::RateChange::aligned_start(tick, None);
        }
        true
    }

    pub fn recheck(&mut self, bodies: &mut Bodies, id: BodyId, events: &mut Events) -> bool {
        let group = self.group[id];
        if group == NONE { return false; }
        self.release(bodies, group, true, None, events);
        true
    }

    pub fn gravity_changed(&mut self, bodies: &mut Bodies, world: InstanceId, first: usize, events: &mut Events) -> bool {
        let mut changed = false;
        for root in 0..self.head.len() {
            if self.head[root] != NONE && bodies.meta[root].world == world {
                // A rebalanced support can stay asleep on this same step (Studio sleep-writes).
                // Gravity and velocity writes wake a body on the same world grid.
                let change = super::rows::RateChange::aligned_start(first, None);
                self.release(bodies, root, true, change, events);
                changed = true;
            }
        }
        changed
    }

    fn release(&mut self, bodies: &mut Bodies, root: BodyId, keep_quiet: bool, rate_change: Option<super::rows::RateChange>, events: &mut Events) {
        let mut current = self.head[root];
        self.head[root] = NONE;
        while current != NONE {
            self.detach_rider(current);
            self.group[current] = NONE;
            bodies.meta[current].recheck = keep_quiet;
            bodies.meta[current].rate_change = rate_change;
            bodies.meta[current].flight_gravity = None;
            bodies.meta[current].flight_width = 4;
            bodies.meta[current].activity.clear();
            bodies.meta[current].active_since = None;
            if !keep_quiet { bodies.meta[current].quiet = 0.0; }
            bodies.meta[current].prepared = false;
            bodies.activate(current);
            events.woke(&bodies.parts[bodies.meta[current].parts.clone()]);
            self.changed.push(current);
            bodies.notice(current, super::rows::BodyChangeKind::Woke);
            current = self.next[current];
        }
    }

    /// Put every awake body of each quiet island to sleep.
    pub fn put_quiet_islands_to_sleep(&mut self, bodies: &mut Bodies, islands: &mut Islands) -> bool {
        let mut changed = false;
        for &id in &bodies.awake {
            let root = islands.root(id);
            if islands.quiet[root] {
                self.group[id] = root;
                self.changed.push(id);
                self.next[id] = self.head[root];
                self.head[root] = id;
                self.attach_rider(bodies, id);
                if bodies.observed {
                    bodies.changes.push(super::rows::BodyChange { body: id, root: bodies.meta[id].root, kind: super::rows::BodyChangeKind::Slept });
                }
                // A supported rider can go idle with a suspension velocity
                // too small to move its centre by one float (standing-onset).
                // Scripts still see that velocity, including on the next jump.
                let y = bodies.pos[id].y;
                let vy = bodies.velocity.linear[id].y;
                let retain = bodies.meta[id].support.is_some() && !bodies.meta[id].contact
                    && bodies.meta[id].start.y == y && y + vy * (2.0 / 240.0) == y;
                bodies.velocity.linear[id] = if retain { Vec3::Y * vy } else { Vec3::ZERO };
                bodies.velocity.spin[id] = Vec3::ZERO;
                changed = true;
            }
        }
        changed
    }

    fn attach_rider(&mut self, bodies: &Bodies, rider: BodyId) {
        let Some(floor) = bodies.meta[rider].support.filter(|&id| bodies.inv_mass[id] == 0.0) else { return };
        let first = self.supports[floor].first;
        if first != NONE { self.supports[first].previous = rider; }
        self.supports[rider].floor = floor;
        self.supports[rider].next = first;
        self.supports[floor].first = rider;
    }

    fn detach_rider(&mut self, rider: BodyId) {
        let link = self.supports[rider];
        if link.floor == NONE { return; }
        if link.previous == NONE { self.supports[link.floor].first = link.next; }
        else { self.supports[link.previous].next = link.next; }
        if link.next != NONE { self.supports[link.next].previous = link.previous; }
        self.supports[rider] = Support { first: link.first, ..Support::EMPTY };
    }

    pub fn finish(&mut self, bodies: &mut Bodies, islands: &mut Islands, frame: super::rows::Schedule, gravity: Vec3) -> bool {
        let dt = frame.frame_dt;
        // Sleep is published on the next pass after the last integrated
        // pose. In a world of coarse bodies that can be four ticks later.
        let last_pass = if gravity == Vec3::ZERO && bodies.awake.iter().any(|&id|
            bodies.meta[id].activity.free().is_some_and(|rest| rest.ready.is_some())) {
            let sleeping = self.group.iter().any(|&id| id != NONE);
            (frame.first..frame.first + frame.count).rev().find(|&tick| sleeping || bodies.awake.iter().any(|&id| {
                let m = &bodies.meta[id];
                !m.held && m.clock().starting(tick).is_some()
            }))
        } else { None };
        // Studio 0.751: a two-stud cube started at 0.27 rad/s can sleep after half a second;
        // starting at 0.3 it spins through 0.27 and only stops near 0.24. Approximate that
        // history by smoothing rim speed to 89% over the first quiet interval.
        let blend = 1.0 - (-dt / 0.24).exp();
        for &id in &bodies.awake {
            let m = &mut bodies.meta[id];
            let active = *m.active_since.get_or_insert(frame.first);
            if let Some(history) = m.activity.free() && !m.recheck {
                let root = islands.root(id);
                islands.quiet[root] &= history.ready.zip(last_pass).is_some_and(|(ready, at)| at > ready);
                continue;
            }
            let (v, w) = (bodies.velocity.linear[id], bodies.velocity.spin[id]);
            let dv = (v - m.last_linear).length();
            let dw = (w - m.last_spin).length() * m.radius;
            // Studio 0.747 unsupported-drift, two client takes: 0.2 studs/s and 0.2 rad/s
            // stopped at frame 34 after release at frame 3, with either CanCollide value.
            let free_rest = gravity == Vec3::ZERO;
            let ball = matches!(m.flight_shape, super::FlightShape::Ball { .. });
            let slow = if m.contact {
                m.sleep_rim = 0.0;
                let rim_limit = if ball { BALL_RIM } else { RIM };
                v.length_squared() < LINEAR * LINEAR && w.length() * m.radius < rim_limit
            } else {
                // In free launches a two-stud cube spinning at 0.2 rad/s slept while moving at 0.18
                // studs/s but stayed awake at 0.25. Balls use the diagonal of their bounding box too.
                let radius = if ball { m.radius * 3.0_f32.sqrt() } else { m.radius };
                m.sleep_rim += (w.length() * radius - m.sleep_rim) * blend;
                v.length_squared() / (LINEAR * LINEAR) + m.sleep_rim * m.sleep_rim / (RIM * RIM) < 1.0
            };
            let balanced = !m.recheck || (bodies.pos[id] - m.start).length_squared() <= (LINEAR * dt).powi(2);
            let root = islands.root(id);
            let eligible = balanced && !m.held && slow;
            if let Some(history) = m.activity.vertical() && !m.recheck {
                let mut asleep = false;
                if let Some((at, ..)) = history.solved.resting {
                    asleep = frame.first + frame.count > at;
                    if asleep { m.quiet = CONTACT_QUIET_TIME; }
                }
                islands.quiet[root] &= asleep;
                continue;
            }
            if m.level_support && m.contact && !m.constrained {
                // Studio sleep-speeds and sleep-writes, both takes: the quiet
                // interval follows the world clock. A newborn spends its first
                // tick in free fall. The solver's small downward support bias
                // varies with stride, even when the load has not changed.
                let elapsed = if m.quiet == 0.0 {
                    ((frame.first + 2) & 3) + usize::from(!m.first)
                } else { (m.quiet * 240.0).round() as usize };
                // Motion of a supporting plane can be entirely in the
                // position solve. Keep the warm-up, but require the last
                // 16 ticks to be quiet after the plane stops.
                let moved = (bodies.pos[id] - m.start).length_squared() > (LINEAR * dt).powi(2);
                let duration = elapsed + frame.count;
                let duration = if moved { duration.min(LEVEL_SLEEP_TICKS - STILL_TICKS - 1) } else { duration };
                m.quiet = if eligible { duration as f32 / 240.0 } else { 0.0 };
                islands.quiet[root] &= level_settled(m.quiet, 0);
                continue;
            }
            let rest = eligible && (m.contact || m.constrained || free_rest)
                && dv < ACCELERATION * dt && dw < ACCELERATION * dt;
            m.quiet = if rest { m.quiet + dt } else { 0.0 };
            if free_rest && !m.contact && !m.constrained && w == Vec3::ZERO {
                // The motion history spans two eight-tick samples. In
                // awake-visual-members a late stop retains the original
                // activation time, rounded onto the 60 Hz world clock.
                let ready = ((active + 2) & !3) + 124;
                islands.quiet[root] &= frame.first + frame.count > ready && m.quiet >= 16.0 / 240.0;
                continue;
            }
            let quiet_time = if m.contact { CONTACT_QUIET_TIME } else { FREE_QUIET_TIME };
            islands.quiet[root] &= m.quiet >= quiet_time;
        }
        self.put_quiet_islands_to_sleep(bodies, islands)
    }
}

