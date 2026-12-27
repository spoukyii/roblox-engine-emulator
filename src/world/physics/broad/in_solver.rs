//! What the crate `solver` has of `world::physics::broad`, which itself is in `engine`

use super::*;
use glam::Vec3;
use super::super::collide::Pose;

#[derive(Clone, Copy, Default, PartialEq)]
#[doc(hidden)]
pub struct Bounds { #[doc(hidden)] pub lo: Vec3, #[doc(hidden)] pub hi: Vec3 }

impl Bounds {
    /// Whether no two regions overlap, but for the pairs that `apart` says cannot meet.
    pub fn disjoint<T>(regions: &mut [(Self, T)], apart: impl Fn(&T, &T) -> bool) -> bool {
        regions.sort_unstable_by(|(a, _), (b, _)| a.lo.x.total_cmp(&b.lo.x));
        for (i, (a, first)) in regions.iter().enumerate() {
            for (b, second) in &regions[i + 1..] {
                if b.lo.x > a.hi.x { break; }
                if a.overlaps(*b) && !apart(first, second) { return false; }
            }
        }
        true
    }

    /// One local box encloses every collidable piece, at every orientation.
    /// Include the rounding of the two pose compositions and world-space AABB.
    /// A corner traverses fewer than 32 multiply/adds. Twice that allowance
    /// covers outward rounding of both the hull and each enclosed shape.
    pub fn walker_hull(b: &Bodies, id: BodyId, turned: bool) -> Option<Self> {
        let m = &b.meta[id];
        let mut bounds: Option<Self> = None;
        for piece in &b.shapes[m.shapes.clone()] {
            if !piece.collidable { continue; }
            if !matches!(piece.floor_geometry, FloorGeometry::Collider) || piece.centre != Vec3::ZERO
                || !turned && piece.from_body.rot != glam::Mat3::IDENTITY { return None; }
            // (a body's frame is the world's when it is assembled, so a rig that spawned turned keeps that turn in its pieces)
            let at = Self::at(piece.from_body, Vec3::ZERO, piece.half);
            bounds = Some(bounds.map_or(at, |all| all.join(at)));
        }
        let bounds = bounds?;
        bounds.finite().then_some(bounds)
    }

    /// A CFrame write can leave a non-axis-aligned part in the body frame.
    /// The current column still blocks its neighbours, even when that body
    /// stays on the ordinary path. Use the same oriented box as Bounds::of.
    pub fn walker_column(b: &Bodies, id: BodyId, pose: Pose) -> Option<Self> {
        let mut bounds: Option<Self> = None;
        for piece in &b.shapes[b.meta[id].shapes.clone()] {
            if !piece.collidable { continue; }
            if !matches!(piece.floor_geometry, FloorGeometry::Collider) { return None; }
            let at = Self::at(pose.compose(piece.from_body), piece.centre, piece.half);
            if !at.finite() { return None; }
            bounds = Some(bounds.map_or(at, |all| all.join(at)));
        }
        bounds.map(|b| b.swept(Vec3::ZERO, super::super::solver::MARGIN))
    }

    pub fn walker(self, radius: f32, pose: Pose, moved: Vec3, spin: Vec3, dt: f32) -> Option<Self> {
        const ROUNDING: f32 = 64.0 * f32::EPSILON;
        let scale = pose.pos.abs().max_element() + moved.abs().max_element() + radius;
        let pad = super::super::solver::MARGIN + radius * (spin.length() * dt).min(2.0) + ROUNDING * scale;
        let bounds = Self::at(pose, (self.lo + self.hi) * 0.5, (self.hi - self.lo) * 0.5);
        let swept = bounds.swept(moved, pad);
        swept.finite().then_some(swept)
    }

    #[doc(hidden)]
    pub fn finite(self) -> bool { self.lo.is_finite() && self.hi.is_finite() }
    fn area(self) -> f32 { let d = self.hi - self.lo; d.x * d.y + d.x * d.z + d.y * d.z }
    pub fn join(self, other: Self) -> Self { Self { lo: self.lo.min(other.lo), hi: self.hi.max(other.hi) } }
    pub fn meets(self, b: Self) -> bool { self.overlaps(b) }
    #[doc(hidden)]
    pub fn overlaps(self, b: Self) -> bool { self.lo.cmple(b.hi).all() && b.lo.cmple(self.hi).all() }
    #[doc(hidden)]
    pub fn contains(self, b: Self) -> bool { self.lo.cmple(b.lo).all() && self.hi.cmpge(b.hi).all() }

    pub fn of_collider(shape: &Collider) -> Self { Self::of(shape) }

    #[doc(hidden)]
    #[inline]
    pub fn of(shape: &Collider) -> Self {
        Self::at(shape.pose, shape.centre, shape.half)
    }

    /// Spatial cells used by adaptive stepping and wake-up. The upper
    /// endpoint is open. Unit cubes around 0, 8, 24 and 504 distinguish
    /// this reciprocal from exact division and from the next lower float.
    #[doc(hidden)]
    pub fn cells(self) -> Self {
        let pad = Vec3::splat(0.3);
        let rate = 0.125_f32.next_down();
        Self { lo: ((self.lo - pad) * rate).floor(), hi: ((self.hi + pad) * rate).ceil() - Vec3::ONE }
    }

    pub(crate) fn at(pose: Pose, centre: Vec3, half: Vec3) -> Self {
        let half = pose.rot.x_axis.abs() * half.x + pose.rot.y_axis.abs() * half.y + pose.rot.z_axis.abs() * half.z;
        let centre = pose.pos + pose.rot * centre;
        Self { lo: centre - half, hi: centre + half }
    }

    #[doc(hidden)]
    #[inline]
    pub fn mesh_floor(bodies: &Bodies, piece: &Collider) -> Option<Self> {
        if !piece.collidable { return None; }
        let FloorGeometry::Mesh(mesh) = &piece.floor_geometry else { return None };
        let frame = bodies.endpoint_pose(piece.part)?;
        // The sharp sheet can be farther from the contact core than a Humanoid's entire reach.
        // Include the first physical piece too, so clearance checks see its contact bounds.
        let bounds = Self::at(frame, mesh.centre, mesh.half).join(Self::of(piece));
        bounds.finite().then_some(bounds)
    }

    pub fn swept(self, moved: Vec3, pad: f32) -> Self {
        let pad = Vec3::splat(pad);
        Self { lo: self.lo + moved.min(Vec3::ZERO) - pad, hi: self.hi + moved.max(Vec3::ZERO) + pad }
    }
}

#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Proxy { #[doc(hidden)] pub slot: usize, #[doc(hidden)] pub bounds: Bounds }

#[doc(hidden)]
pub const NONE: usize = usize::MAX;

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Node {
    bounds: Bounds,
    parent: usize,
    left: usize,
    right: usize,
    #[doc(hidden)]
    pub height: u32,
}

impl Node {
    fn leaf(slot: usize, bounds: Bounds) -> Self {
        Self { bounds, parent: NONE, left: NONE, right: slot, height: 0 }
    }
}

#[doc(hidden)]
pub struct Tree {
    #[doc(hidden)]
    pub nodes: Vec<Node>,
    #[doc(hidden)]
    pub root: usize,
    leaves: Vec<usize>,
    spare: Vec<usize>,
}

impl Default for Tree {
    fn default() -> Self { Self { nodes: Vec::new(), root: NONE, leaves: Vec::new(), spare: Vec::new() } }
}

impl Tree {
    #[doc(hidden)]
    pub fn build(&mut self, entries: &mut [Proxy]) {
        self.nodes.clear();
        self.spare.clear();
        self.leaves.fill(NONE);
        self.root = if entries.is_empty() { NONE } else { self.branch(entries, NONE) };
    }

    fn allocate(&mut self, node: Node) -> usize {
        if let Some(at) = self.spare.pop() {
            self.nodes[at] = node;
            at
        } else {
            self.nodes.push(node);
            self.nodes.len() - 1
        }
    }

    fn record(&mut self, slot: usize, node: usize) {
        if slot >= self.leaves.len() { self.leaves.resize(slot + 1, NONE); }
        self.leaves[slot] = node;
    }

    fn branch(&mut self, entries: &mut [Proxy], parent: usize) -> usize {
        let bounds = entries.iter().skip(1).fold(entries[0].bounds, |b, entry| b.join(entry.bounds));
        let at = self.allocate(Node { parent, ..Node::leaf(entries[0].slot, bounds) });
        if entries.len() == 1 {
            self.record(entries[0].slot, at);
        } else {
            let axis = (bounds.hi - bounds.lo).max_position();
            let middle = entries.len() / 2;
            let centre = |p: &Proxy| p.bounds.lo[axis] + p.bounds.hi[axis];
            entries.select_nth_unstable_by(middle, |a, b| centre(a).total_cmp(&centre(b)).then(a.slot.cmp(&b.slot)));
            let (left, right) = entries.split_at_mut(middle);
            let left = self.branch(left, at);
            let right = self.branch(right, at);
            self.nodes[at].left = left;
            self.nodes[at].right = right;
            self.update(at);
        }
        at
    }

    fn update(&mut self, at: usize) {
        let n = self.nodes[at];
        self.nodes[at].bounds = self.nodes[n.left].bounds.join(self.nodes[n.right].bounds);
        self.nodes[at].height = 1 + self.nodes[n.left].height.max(self.nodes[n.right].height);
    }

    fn replace(&mut self, parent: usize, old: usize, new: usize) {
        if parent == NONE { self.root = new; }
        else if self.nodes[parent].left == old { self.nodes[parent].left = new; }
        else { debug_assert_eq!(self.nodes[parent].right, old); self.nodes[parent].right = new; }
        self.nodes[new].parent = parent;
    }

    fn refit(&mut self, mut at: usize) {
        while at != NONE {
            let n = self.nodes[at];
            let (tall, short) = if self.nodes[n.left].height > self.nodes[n.right].height { (n.left, n.right) } else { (n.right, n.left) };
            if self.nodes[tall].height > self.nodes[short].height + 1 {
                let t = self.nodes[tall];
                let (keep, adopt) = if self.nodes[t.left].height > self.nodes[t.right].height { (t.left, t.right) } else { (t.right, t.left) };
                self.replace(n.parent, at, tall);
                self.nodes[tall].left = at;
                self.nodes[tall].right = keep;
                self.nodes[at].parent = tall;
                self.nodes[at].left = short;
                self.nodes[at].right = adopt;
                self.nodes[adopt].parent = at;
                self.update(at);
                at = tall;
            }
            self.update(at);
            at = self.nodes[at].parent;
        }
    }

    fn insert(&mut self, leaf: usize) {
        if self.root == NONE { self.root = leaf; return; }
        let bounds = self.nodes[leaf].bounds;
        let mut sibling = self.root;
        while self.nodes[sibling].left != NONE {
            let n = self.nodes[sibling];
            let cost = |at: usize| {
                let b = self.nodes[at].bounds;
                b.join(bounds).area() - b.area()
            };
            let left = cost(n.left);
            let right = cost(n.right);
            sibling = if left < right || (left == right && self.nodes[n.left].height < self.nodes[n.right].height) { n.left } else { n.right };
        }
        let old_parent = self.nodes[sibling].parent;
        let parent = self.allocate(Node { parent: old_parent, left: sibling, right: leaf, bounds: bounds.join(self.nodes[sibling].bounds), height: 1 });
        self.replace(old_parent, sibling, parent);
        self.nodes[sibling].parent = parent;
        self.nodes[leaf].parent = parent;
        self.refit(parent);
    }

    fn detach(&mut self, leaf: usize) {
        let parent = self.nodes[leaf].parent;
        self.nodes[leaf].parent = NONE;
        if parent == NONE { self.root = NONE; return; }
        let p = self.nodes[parent];
        let sibling = if p.left == leaf { p.right } else { p.left };
        self.replace(p.parent, parent, sibling);
        self.spare.push(parent);
        self.refit(p.parent);
    }

    #[doc(hidden)]
    pub fn set(&mut self, slot: usize, bounds: Bounds) {
        let leaf = self.leaves.get(slot).copied().unwrap_or(NONE);
        if leaf == NONE {
            let leaf = self.allocate(Node::leaf(slot, bounds));
            self.record(slot, leaf);
            self.insert(leaf);
        } else if self.nodes[leaf].bounds != bounds {
            let parent = self.nodes[leaf].parent;
            if parent == NONE || self.nodes[parent].bounds.contains(bounds) {
                self.nodes[leaf].bounds = bounds;
                self.refit(parent);
            } else {
                self.detach(leaf);
                self.nodes[leaf].bounds = bounds;
                self.insert(leaf);
            }
        }
    }

    #[doc(hidden)]
    pub fn remove(&mut self, slot: usize) {
        let Some(entry) = self.leaves.get_mut(slot) else { return };
        let leaf = std::mem::replace(entry, NONE);
        if leaf != NONE { self.detach(leaf); self.spare.push(leaf); }
    }

    #[doc(hidden)]
    pub fn overlaps(&self, bounds: Bounds, mut found: impl FnMut(usize)) {
        if self.root != NONE { self.query(self.root, bounds, &mut found); }
    }

    fn query(&self, at: usize, bounds: Bounds, found: &mut impl FnMut(usize)) {
        let node = &self.nodes[at];
        if !node.bounds.overlaps(bounds) { return; }
        if node.left == NONE { found(node.right); }
        else { self.query(node.left, bounds, found); self.query(node.right, bounds, found); }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[doc(hidden)]
pub struct Pair(#[doc(hidden)] pub usize, #[doc(hidden)] pub usize);

impl Pair {
    #[doc(hidden)]
    pub fn touch_order(self, bodies: &Bodies) -> [&Collider; 2] {
        let (a, b) = (&bodies.shapes[self.0], &bodies.shapes[self.1]);
        if a.serial <= b.serial { [a, b] } else { [b, a] }
    }

    // Studio 0.747 events/touch-admission-order: pairs report in the order of their
    // earlier Workspace entrant. Within a pair the older instance still reports first.
    #[doc(hidden)]
    pub fn touch_key(self, bodies: &Bodies) -> [(u64, u32); 2] {
        let key = |shape: &Collider| (shape.entered, shape.serial);
        let a = key(&bodies.shapes[self.0]);
        let b = key(&bodies.shapes[self.1]);
        if a <= b { [a, b] } else { [b, a] }
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct BroadChunk {
    #[doc(hidden)]
    pub pairs: Vec<Pair>,
    #[doc(hidden)]
    pub held: Vec<Pair>,
    #[doc(hidden)]
    pub touch_pairs: Vec<Pair>,
    #[doc(hidden)]
    pub wake: Vec<BodyId>,
}

#[derive(Default)]
#[doc(hidden)]
pub struct MovingGeometry {
    #[doc(hidden)]
    pub tree: Tree,
    /// Sharp mesh surfaces are indexed once per part. Rigid contact gathers use their own trees.
    #[doc(hidden)]
    pub mesh_floors: Tree,
    #[doc(hidden)]
    pub slots: Vec<usize>,
    scratch: Vec<Proxy>,
    #[doc(hidden)]
    pub membership_changed: bool,
    #[doc(hidden)]
    pub epoch: u64,
    #[doc(hidden)]
    pub bodies: Vec<(u64, Bounds)>,
}

impl MovingGeometry {
    #[doc(hidden)]
    pub fn prepare(&mut self, bodies: &Bodies) {
        self.epoch += 1;
        self.bodies.resize(bodies.meta.len(), (0, Bounds::default()));
        let epoch = self.epoch;
        let mut measure = |index: usize| {
            let shape = &bodies.shapes[index];
            let bounds = Bounds::of(shape);
            if let Some(sharp) = Bounds::mesh_floor(bodies, shape) { self.mesh_floors.set(index, sharp); }
            let entry = &mut self.bodies[shape.body];
            *entry = (epoch, if entry.0 == epoch { entry.1.join(bounds) } else { bounds });
            bounds
        };
        if self.membership_changed {
            self.slots.clear();
            self.scratch.clear();
            for &id in &bodies.awake {
                if !bodies.live(id) || bodies.inv_mass[id] == 0.0 { continue; }
                for index in bodies.meta[id].shapes.clone() {
                    if !bodies.shapes[index].collidable { continue; }
                    let bounds = measure(index);
                    if bounds.finite() {
                        self.scratch.push(Proxy { slot: self.slots.len(), bounds });
                        self.slots.push(index);
                    }
                }
            }
            self.tree.leaves.clear();
            self.tree.build(&mut self.scratch);
            self.membership_changed = false;
        } else {
            // This tree is rebuilt top down at membership changes. Each leaf
            // belongs to an awake piece and follows its parent in the node array.
            for i in (0..self.tree.nodes.len()).rev() {
                let node = self.tree.nodes[i];
                self.tree.nodes[i].bounds = if node.left == NONE {
                    measure(self.slots[node.right])
                } else {
                    self.tree.nodes[node.left].bounds.join(self.tree.nodes[node.right].bounds)
                };
            }
        }
    }
}
