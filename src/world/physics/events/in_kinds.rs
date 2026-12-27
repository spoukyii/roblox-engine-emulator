//! What the crate `kinds` has of `world::physics::events`, which itself is in `motion`

use super::*;
use crate::reflection::ClassId;
use crate::reflection::NameId;
use rustc_hash::FxHashMap;

#[doc(hidden)]
pub type PartPair = (InstanceId, InstanceId);

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum TouchSample { Start, Step, Published }

#[doc(hidden)]
pub fn ordered(a: InstanceId, b: InstanceId) -> PartPair {
    (a.min(b), a.max(b))
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct TouchNames {
    #[doc(hidden)]
    pub begin: NameId,
    #[doc(hidden)]
    pub end: NameId,
    #[doc(hidden)]
    pub can_touch: NameId,
    #[doc(hidden)]
    pub transmitter: ClassId,
    #[doc(hidden)]
    pub humanoid: ClassId,
    #[doc(hidden)]
    pub model: ClassId,
    #[doc(hidden)]
    pub world_root: ClassId,
    #[doc(hidden)]
    pub part: ClassId,
}

impl TouchNames {
    #[doc(hidden)]
    pub fn resolve(r: &Reflection) -> Option<Self> {
        Some(Self { begin: r.name_id("Touched")?, end: r.name_id("TouchEnded")?, can_touch: r.name_id("CanTouch")?,
            transmitter: r.class_id("TouchTransmitter")?, humanoid: r.class_id("Humanoid")?, model: r.class_id("Model")?,
            world_root: r.class_id("WorldRoot")?, part: r.class_id("BasePart")? })
    }
}

/// The listening Humanoid each end of a pair is a part of the character of.
#[doc(hidden)]
pub fn limb_owners(limbs: &FxHashMap<InstanceId, InstanceId>, (a, b): PartPair) -> [Option<InstanceId>; 2] {
    if limbs.is_empty() { return [None; 2]; }
    [limbs.get(&a).copied(), limbs.get(&b).copied()]
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Link {
    #[doc(hidden)]
    pub edge: usize,
    #[doc(hidden)]
    pub end: usize,
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Touch {
    #[doc(hidden)]
    pub parts: [InstanceId; 2],
    slots: [usize; 2],
    seen: u64,
    began: u64,
    overlap: u64,
    #[doc(hidden)]
    pub scheduled: bool,
    #[doc(hidden)]
    pub placement: bool,
    #[doc(hidden)]
    pub open: bool,
    #[doc(hidden)]
    pub reported: u8,
    #[doc(hidden)]
    pub can_report: bool,
    sensor: bool,
    early_end_frame: Option<u64>,
}

impl Touch {
    #[doc(hidden)]
    pub fn touching_at_start(&self, frame: u64) -> bool { self.early_end_frame == Some(frame) }

    #[doc(hidden)]
    pub fn restart(&mut self, transitions: &mut Vec<(bool, PartPair, u8)>) {
        if !self.open { return; }
        if self.can_report && self.reported != 0 {
            transitions.push((false, (self.parts[0], self.parts[1]), self.reported));
        }
        self.open = false;
        self.reported = 0;
    }
}

#[doc(hidden)]
pub const BOTH_ENDS: u8 = 0b11;

/// Only observed pairs acquire an edge. Their moving endpoints put them on the
/// next frame's check list. Contacts between two resting bodies stay in place.
#[derive(Default)]
#[doc(hidden)]
pub struct TouchPairs {
    #[doc(hidden)]
    pub adjacent: Vec<Vec<Link>>,
    #[doc(hidden)]
    pub edges: Vec<Touch>,
    #[doc(hidden)]
    pub free: Vec<usize>,
    #[doc(hidden)]
    pub check: Vec<usize>,
    next: Vec<usize>,
    #[doc(hidden)]
    pub early_end_frame: Option<u64>,
    #[doc(hidden)]
    pub placements: Vec<usize>,
    #[doc(hidden)]
    pub transitions: Vec<(bool, PartPair, u8)>,
}

impl TouchPairs {
    #[doc(hidden)]
    pub fn has_open(&self, part: InstanceId) -> bool {
        self.adjacent.get(part.index as usize).is_some_and(|links| links.iter().any(|link| {
            let edge = &self.edges[link.edge];
            edge.open && edge.parts[link.end] == part
        }))
    }

    /// Whether a touch between the two parts goes on.
    #[doc(hidden)]
    pub fn is_open(&self, pair: [InstanceId; 2]) -> bool {
        self.find(pair).is_some_and(|at| self.edges[at].open)
    }

    /// Whether a touch of `part` goes on that CanTouch of one of its ends muted.
    #[doc(hidden)]
    pub fn muted(&self, part: InstanceId) -> bool {
        self.adjacent.get(part.index as usize).is_some_and(|links| links.iter().any(|link| {
            let edge = &self.edges[link.edge];
            edge.open && !edge.can_report && edge.parts[link.end] == part
        }))
    }

    #[inline]
    pub fn check_part(&mut self, part: InstanceId, placement: bool) {
        let Some(links) = self.adjacent.get(part.index as usize) else { return };
        for link in links {
            let touch = &mut self.edges[link.edge];
            if touch.parts[link.end] != part { continue; }
            if !touch.scheduled {
                touch.scheduled = true;
                self.check.push(link.edge);
            }
            if placement && touch.open && !touch.placement {
                touch.placement = true;
                self.placements.push(link.edge);
            }
        }
    }

    pub fn observe(&mut self, (a, b): PartPair, frame: u64, sensor: bool, can_report: bool, sample: TouchSample) {
        let parts = [a, b];
        let index = parts.map(|p| p.index as usize);
        // In events/touch-impact a new overlap after flight first fires on the next
        // physical sample. A pair placed already intersecting can begin and end in one frame.
        let report_now = can_report && sample != TouchSample::Published;
        if let Some(edge) = self.find(parts) {
            let touch = &mut self.edges[edge];
            touch.can_report = can_report;
            if !sensor && sample == TouchSample::Start && touch.reported != 0 {
                touch.early_end_frame = Some(frame);
                self.early_end_frame = Some(frame);
            }
            // Studio 0.747 events/filter-switch-causes: disabling a local NoCollisionConstraint
            // preserves this overlap. Its physical response can still separate the parts this frame.
            if touch.sensor != sensor {
                touch.sensor = sensor;
                touch.early_end_frame = Some(frame);
                self.early_end_frame = Some(frame);
            }
            // A solid contact carried into this callback may separate
            // more than once. Reopening it does not make it a new arrival.
            if (!touch.open || report_now && touch.reported == 0) && (sensor || !touch.touching_at_start(frame)) {
                touch.began = frame;
            }
            touch.open = true;
            if report_now && touch.reported != BOTH_ENDS {
                self.transitions.push((true, (a, b), BOTH_ENDS ^ touch.reported));
                touch.reported = BOTH_ENDS;
            }
            touch.seen = frame;
            touch.overlap = frame;
            if sample == TouchSample::Published { touch.early_end_frame = None; }
            if !touch.scheduled {
                touch.scheduled = true;
                self.check.push(edge);
            }
            return;
        }
        if !can_report { return; }
        let last = index[0].max(index[1]);
        if self.adjacent.len() <= last { self.adjacent.resize_with(last + 1, Vec::new); }
        let slots = index.map(|i| self.adjacent[i].len());
        let reported = if report_now { BOTH_ENDS } else { 0 };
        let early_end_frame = (!sensor && sample == TouchSample::Start).then_some(frame);
        if early_end_frame.is_some() { self.early_end_frame = early_end_frame; }
        let touch = Touch { parts, slots, seen: frame, began: frame, overlap: frame, scheduled: true, placement: false, open: true,
            reported, can_report, sensor, early_end_frame };
        let edge = if let Some(i) = self.free.pop() {
            self.edges[i] = touch;
            i
        } else {
            self.edges.push(touch);
            self.edges.len() - 1
        };
        for (end, i) in index.into_iter().enumerate() { self.adjacent[i].push(Link { edge, end }); }
        self.check.push(edge);
        if report_now { self.transitions.push((true, (a, b), BOTH_ENDS)); }
    }

    #[doc(hidden)]
    pub fn find(&self, parts: [InstanceId; 2]) -> Option<usize> {
        let left = self.adjacent.get(parts[0].index as usize)?;
        let right = self.adjacent.get(parts[1].index as usize)?;
        let (links, side) = if left.len() <= right.len() { (left, 0) } else { (right, 1) };
        links.iter().find_map(|link| {
            let touch = &self.edges[link.edge];
            (touch.parts[link.end] == parts[side] && touch.parts[link.end ^ 1] == parts[side ^ 1]).then_some(link.edge)
        })
    }

    #[doc(hidden)]
    pub fn gap(&mut self, pair: PartPair, depth: f32, frame: u64, sensor: bool, can_report: bool, sample: TouchSample) {
        let Some(edge) = self.find([pair.0, pair.1]) else { return };
        let touch = &mut self.edges[edge];
        if !sensor && sample == TouchSample::Published && !touch.touching_at_start(frame) { return; }
        // A contact first reported in this callback is settled at
        // publication. A returning pair can have a gap between starts.
        if !sensor && sample == TouchSample::Step && touch.began == frame { return; }
        touch.can_report = can_report;
        if touch.open {
            touch.seen = frame;
            // A sensor can separate on a later physical start in the same callback.
            // At publication defer that edge unless the entire transit fit in this frame.
            let defer = sensor && sample == TouchSample::Published && touch.overlap == frame && touch.began != frame;
            if depth < 0.0 && !defer {
                touch.open = false;
                if can_report { self.transitions.push((false, pair, touch.reported)); }
                touch.reported = 0;
            }
        }
    }

    #[doc(hidden)]
    pub fn hold_unstepped(&mut self, frame: u64, mut held: impl FnMut([InstanceId; 2]) -> bool) {
        for &edge in &self.check {
            let touch = &mut self.edges[edge];
            if touch.open && !touch.sensor && touch.seen != frame && held(touch.parts) { touch.seen = frame; }
        }
    }

    /// Studio 0.747 seed/ball-drop: the six impacts fire Touched in the impact frame,
    /// the first five fire TouchEnded in the following frame, and the final contact rests.
    pub fn finish(&mut self, frame: u64, mut moving: impl FnMut(InstanceId) -> bool) {
        for i in 0..self.check.len() {
            let edge = self.check[i];
            let touch = &mut self.edges[edge];
            if !touch.open || touch.seen != frame {
                self.end(edge);
            } else if touch.parts.into_iter().any(&mut moving) {
                // A rebound can leave the swept bounds and drop the pair from the last
                // broadphase pass. A placed contact still ends at this publication.
                if !touch.sensor && touch.early_end_frame == Some(frame) {
                    self.end(edge);
                } else {
                    self.next.push(edge);
                }
            } else {
                touch.scheduled = false;
            }
        }
        self.check.clear();
        std::mem::swap(&mut self.check, &mut self.next);
    }

    fn end(&mut self, edge: usize) {
        let Touch { parts, slots, open, can_report, reported, .. } = self.edges[edge];
        for (part, at) in parts.into_iter().zip(slots) {
            let neighbours = &mut self.adjacent[part.index as usize];
            neighbours.swap_remove(at);
            if let Some(replacement) = neighbours.get(at) {
                self.edges[replacement.edge].slots[replacement.end] = at;
            }
        }
        self.edges[edge].open = false;
        self.free.push(edge);
        if open && can_report && reported != 0 { self.transitions.push((false, (parts[0], parts[1]), reported)); }
    }
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct BlastNames {
    #[doc(hidden)]
    pub class: ClassId,
    #[doc(hidden)]
    pub workspace: ClassId,
    #[doc(hidden)]
    pub field: ClassId,
    #[doc(hidden)]
    pub position: NameId,
    #[doc(hidden)]
    pub radius: NameId,
    #[doc(hidden)]
    pub pressure: NameId,
    #[doc(hidden)]
    pub fraction: NameId,
    #[doc(hidden)]
    pub kind: NameId,
    #[doc(hidden)]
    pub craters: crate::reflection::EnumItemId,
    #[doc(hidden)]
    pub hit: NameId,
}

impl BlastNames {
    #[doc(hidden)]
    pub fn resolve(r: &Reflection) -> Option<Self> {
        Some(Self { class: r.class_id("Explosion")?, workspace: r.class_id("Workspace")?, field: r.class_id("ForceField")?,
            position: r.name_id("Position")?, radius: r.name_id("BlastRadius")?, pressure: r.name_id("BlastPressure")?,
            fraction: r.name_id("DestroyJointRadiusPercent")?, kind: r.name_id("ExplosionType")?,
            craters: r.enum_item("ExplosionType", "Craters")?, hit: r.name_id("Hit")? })
    }
}
