//! Observation of a slower assembly by another simulation rate.
//!
//! A later, faster start in the same spatial cell observes a fraction of
//! the last pose interval. The impulse remains complete. Only starts in
//! this callback can shorten that interval (Studio 0.751, gyro startup,
//! peg board and two separated cubes with independently varied speeds).

use glam::{Mat3, Quat, Vec3};
use super::super::{body::Bodies, broad::in_solver::{Bounds, Proxy, Tree}, collide::Pose};

#[derive(Clone, Copy, Default)]
struct Start {
    at: usize,
    width: usize,
    pos: Vec3,
    rot: Quat,
}

#[derive(Default)]
#[doc(hidden)]
pub struct Samples {
    predicted: Vec<(usize, u8, super::DrivenRate)>,
    enabled: bool,
    last: Vec<Start>,
    peers: Vec<Proxy>,
    tree: Tree,
}

fn cells(b: &Bodies, id: usize, at: Start) -> Option<Bounds> {
    let m = &b.meta[id];
    if m.held || !m.valid || m.shapes.len() != 1 || m.parts.len() != 1 || b.inv_mass[id] == 0.0 { return None; }
    let c = &b.shapes[m.shapes.start];
    if !c.collidable { return None; }
    let body = Pose { pos: at.pos, rot: Mat3::from_quat(at.rot) };
    let bounds = Bounds::at(body.compose(c.from_body), c.centre, c.half);
    bounds.finite().then(|| bounds.cells())
}

impl Samples {
    #[doc(hidden)]
    pub fn begin(&mut self, enabled: bool) {
        self.predicted.clear();
        self.last.clear();
        self.enabled = enabled;
    }

    #[doc(hidden)]
    pub fn record(&mut self, slot: usize, at: usize, width: usize, pos: Vec3, rot: Quat) {
        if !self.enabled { return; }
        // Use awake slots so the work is independent of scenery and sleeping piles.
        if slot >= self.last.len() { self.last.resize(slot + 1, Start::default()); }
        self.last[slot] = Start { at, width, pos, rot };
    }

    #[doc(hidden)]
    pub fn retire(&mut self, b: &Bodies, id: usize) {
        // An invalid pose can retire between slices. Mirror the awake
        // list's swap-remove even if its last body had no sample.
        let slot = b.awake_slot[id];
        if slot < self.last.len() {
            if b.awake.len() == self.last.len() { self.last.swap_remove(slot); }
            else { self.last[slot] = Start::default(); }
        }
    }

    #[doc(hidden)]
    pub fn predict(&mut self, id: usize, previous_proxy: u8, rate: super::DrivenRate) {
        self.predicted.push((id, previous_proxy, rate));
    }

    #[doc(hidden)]
    pub fn publish(&mut self, b: &mut Bodies, last_tick: usize) {
        // Only a published free flight owns its speculative rate. A hit
        // in the same callback already selected the real rate in the solver.
        for &(id, previous_proxy, mut rate) in &self.predicted {
            let m = &mut b.meta[id];
            if !m.near && !m.held && !m.constrained && !m.contact {
                // Keep a borrowed rate acquired after prediction. An old
                // one may already have expired when the clock restarted.
                if m.driven_rate.stride == rate.stride && m.driven_rate.proxy_stride != previous_proxy {
                    rate.proxy_stride = m.driven_rate.proxy_stride;
                }
                m.driven_rate = rate;
            }
        }
        if self.last.is_empty() || b.awake.len() < 2 { return; }
        let mut earliest = usize::MAX;
        let mut latest = 0;
        for (&i, s) in b.awake.iter().zip(&mut self.last) {
            // After a mixed-rate impact the borrowed body publishes its
            // full motion. A third body observes the cell at its *end*
            // pose, even after the original partner has left the cell.
            let width = usize::from(b.meta[i].driven_rate.proxy_stride);
            if width != 0 && width < s.width {
                let at = last_tick - last_tick % width;
                *s = Start { at, width, pos: b.pos[i], rot: b.rot[i] };
            }
            if s.width > 1 { earliest = earliest.min(s.at); }
            if matches!(s.width, 1 | 2) { latest = latest.max(s.at); }
        }
        if earliest >= latest { return; }
        self.peers.clear();
        for (slot, (&i, &s)) in b.awake.iter().zip(&self.last).enumerate() {
            // An extra substep for a coupled constraint or an unresolved
            // contact isn't an independent simulation start. It mustn't
            // shorten a nearby body's interval.
            let m = &b.meta[i];
            if m.near && !m.driven_rate.ceiling.is_some_and(|limit| limit > 0) { continue; }
            if matches!(s.width, 1 | 2) && s.at > earliest && let Some(bounds) = cells(b, i, s) {
                self.peers.push(Proxy { slot, bounds });
            }
        }
        if self.peers.is_empty() { return; }
        self.tree.build(&mut self.peers);
        for (slot, &s) in self.last.iter().enumerate() {
            if s.width <= 1 || s.at >= latest { continue; }
            let i = b.awake[slot];
            let Some(region) = cells(b, i, s) else { continue };
            let mut end = s.at;
            self.tree.overlaps(region, |j| {
                let peer = self.last[j];
                if peer.width < s.width && peer.at > end && b.meta[i].world == b.meta[b.awake[j]].world { end = peer.at; }
            });
            if end == s.at || end >= s.at + s.width { continue; }
            let fraction = (end - s.at) as f32 / s.width as f32;
            b.pos[i] = s.pos + (b.pos[i] - s.pos) * fraction;
            if s.rot != b.rot[i] { b.orientation(i, s.rot.slerp(b.rot[i], fraction).normalize()); }
            b.place_shapes(i);
            let m = &mut b.meta[i];
            if !m.near {
                m.predicted.moved = b.pos[i] - m.start;
                if let Some((pos, basis)) = &mut m.predicted.single_pose {
                    *pos = b.pos[i];
                    if basis.is_some() { *basis = Some(b.rot_mat[i] * b.part_pose[m.parts.start].rot); }
                }
                m.predicted.turn = if b.rot[i] == m.start_rot { Quat::IDENTITY } else { (b.rot[i] * m.start_rot.conjugate()).normalize() };
            }
        }
    }
}
