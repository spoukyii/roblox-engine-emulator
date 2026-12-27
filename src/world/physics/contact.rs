use glam::Vec3;
use super::{body::Bodies, broad::Pair, collide::{Manifold, Pose, Shape}, island::Islands};

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Material {
    wf: f32,
    we: f32,
    fw: f32,
    ew: f32,
}
impl Material {
    pub fn from_properties(p: [f32; 6]) -> Self {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        let (f, e, fw, ew) = (finite(p[1]), finite(p[2]), finite(p[3]), finite(p[4]));
        Self { wf: fw * f, we: ew * e, fw, ew }
    }

    #[inline(always)]
    pub fn combine(self, b: Self) -> (f32, f32) {
        // Studio 0.747 material grid: 150 coefficient/weight pairs, including two zero weights.
        let fw = self.fw + b.fw;
        let ew = self.ew + b.ew;
        (
            if fw > 0.0 { (self.wf + b.wf) / fw } else { 0.0 },
            if ew > 0.0 { (self.we + b.we) / ew } else { 0.0 },
        )
    }
}

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Impulse {
    #[doc(hidden)]
    pub feature: u32,
    #[doc(hidden)]
    pub normal: f32,
    #[doc(hidden)]
    pub pose: Vec3,
    #[doc(hidden)]
    pub tangent: Vec3,
}

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Cache {
    #[doc(hidden)]
    pub face_dt: f32,
    #[doc(hidden)]
    pub face_first: u8,
    /// Penetration when the active support plane was selected. A small
    /// change to a persistent feature does not run a new axis search.
    #[doc(hidden)]
    pub face_depth: Option<f32>,
    #[doc(hidden)]
    pub underside: bool,
    #[doc(hidden)]
    pub face_bias: f32,
    #[doc(hidden)]
    pub pose_relaxation: f32,
    #[doc(hidden)]
    pub normal: Vec3,
    #[doc(hidden)]
    pub points: [Impulse; 4],
    anchors: [[Vec3; 2]; 4],
    #[doc(hidden)]
    pub len: usize,
}

impl Cache {
    pub fn refresh(&mut self, manifold: &Manifold, a: &Pose, b: &Pose, slop: f32) {
        let points = &manifold.points[..manifold.len as usize];
        let (ra, rb) = (a.rot.transpose(), b.rot.transpose());
        let mut anchors = [[Vec3::ZERO; 2]; 4];
        for (pair, p) in anchors.iter_mut().zip(points) {
            let half_depth = manifold.normal * (0.5 * p.depth);
            // The narrowphase gives the midpoint between the two surface witnesses.
            *pair = [ra * ((p.pos - a.pos) + half_depth), rb * ((p.pos - b.pos) - half_depth)];
        }
        let compatible = self.len != 0 && self.normal.dot(manifold.normal) >= 0.9;
        let ordered = compatible && self.len == points.len() && points.iter().zip(&self.points).all(|(p, prior)| p.id == prior.feature);
        if !ordered {
            let old = self.points;
            let mut used = [false; 4];
            let mut matched = [false; 4];
            for (i, p) in points.iter().enumerate() {
                self.points[i] = Impulse { feature: p.id, ..Default::default() };
                if compatible && let Some(j) = (0..self.len).find(|&j| !used[j] && old[j].feature == p.id) {
                    self.points[i] = old[j];
                    used[j] = true;
                    matched[i] = true;
                }
            }
            if compatible && matched[..points.len()].contains(&false) && used[..self.len].contains(&false) {
                // A flush edge can change feature classification under a tiny rotation. Limit fallback
                // to the overlap slop and a quarter of the closest corner spacing, on both surfaces.
                let mut radius2 = slop * slop;
                for (i, p) in points.iter().enumerate() {
                    for other in &points[..i] { radius2 = radius2.min(p.pos.distance_squared(other.pos) * 0.0625); }
                }
                loop {
                    let mut nearest = None;
                    let mut best = radius2;
                    for (i, now) in anchors[..points.len()].iter().enumerate().filter(|(i, _)| !matched[*i]) {
                        for (j, prior) in self.anchors[..self.len].iter().enumerate().filter(|(j, _)| !used[*j]) {
                            let distance = now[0].distance_squared(prior[0]).max(now[1].distance_squared(prior[1]));
                            if distance <= radius2 && (nearest.is_none() || distance < best) { nearest = Some((i, j)); best = distance; }
                        }
                    }
                    let Some((i, j)) = nearest else { break };
                    self.points[i] = Impulse { feature: points[i].id, ..old[j] };
                    used[j] = true;
                    matched[i] = true;
                }
            }
        }
        self.anchors = anchors;
        self.normal = manifold.normal;
        self.len = points.len();
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct Contacts {
    #[doc(hidden)]
    pub current: Vec<(Pair, Cache)>,
    previous: Vec<(Pair, Cache)>,
    regions: Islands,
    mixed: Vec<bool>,
    blocked: Vec<bool>,
    shared: bool,
    spheres: bool,
    invalid: Vec<bool>,
    touched: Vec<usize>,
}

// Box pairs struck on the side can transmit the impact through their
// supports. A tall slab has a preferred tipping edge. Until it goes
// over that edge, the floor and the adjacent slab act independently.
fn side_impact(a: &Pose, x: Vec3, b: &Pose, y: Vec3) -> bool {
    if x.y <= x.x.min(x.z) || y.y <= y.x.min(y.z) { return false; }
    let up_a = (a.rot.transpose() * Vec3::Y).abs();
    let up_b = (b.rot.transpose() * Vec3::Y).abs();
    if (a.pos.y - b.pos.y).abs() >= x.dot(up_a).min(y.dot(up_b)) { return false; }

    let slab = |h: Vec3| h.y > h.x.max(h.z) && h.x != h.z;
    if !slab(x) && !slab(y) { return true; }
    let parallel = |u: Vec3, v: Vec3| u.dot(v).abs() >= 1.0 - 2.0 * f32::EPSILON;
    // The same horizontal edge can be local X on one box and Z on the other.
    if ![a.rot.x_axis, a.rot.z_axis].into_iter().any(|axis| parallel(axis, b.rot.x_axis) || parallel(axis, b.rot.z_axis)) {
        return false;
    }

    // One slab is still upright and the vertical through the centre
    // of at least one slab falls outside its local base.
    let upright = |axis: Vec3| axis.y.abs() == axis.abs().max_element();
    let tipped = |up: Vec3, half: Vec3| up.x * half.y > up.y * half.x || up.z * half.y > up.y * half.z;
    (upright(a.rot.y_axis) || upright(b.rot.y_axis)) && (tipped(up_a, x) || tipped(up_b, y))
}

impl Contacts {
    /// A moving part striking a loose box shares impulses with both floor
    /// supports. Select whole connected components before narrowphase
    /// so even contacts found by different workers meet in one solve.
    /// A shared anchored floor does not connect independent groups.
    pub fn couple(&mut self, b: &mut Bodies, driven: &mut Vec<usize>) {
        self.shared = false;
        for &i in driven.iter() { b.meta[i].driven_rate.coupled = false; }
        let mobile = |i: usize| b.inv_mass[i] > 0.0;
        self.spheres = self.current.iter().any(|&(p, _)| {
            let (a, c) = (&b.shapes[p.0], &b.shapes[p.1]);
            mobile(a.body) && mobile(c.body) && b.meta[a.body].single_pair && b.meta[c.body].single_pair
                && matches!((&a.shape, &c.shape), (Shape::Ball { .. }, Shape::Ball { .. }))
        });
        let mixed = |p: Pair| {
            let (a, c) = (&b.shapes[p.0], &b.shapes[p.1]);
            if !mobile(a.body) || !mobile(c.body) { return false; }
            match (&a.shape, &c.shape) {
                (Shape::Ball { .. }, Shape::Box { .. }) | (Shape::Box { .. }, Shape::Ball { .. }) => true,
                (Shape::Box { half: x }, Shape::Box { half: y }) => {
                    b.meta[a.body].driven_rate.slider || b.meta[c.body].driven_rate.slider
                        || side_impact(&a.pose, *x, &c.pose, *y)
                }
                _ => false,
            }
        };
        if !self.current.iter().any(|&(p, _)| mixed(p)) { return; }
        let regions = &mut self.regions;
        regions.begin(b.meta.len(), &b.awake);
        self.mixed.resize(b.meta.len(), false);
        self.blocked.resize(b.meta.len(), false);
        for &i in &b.awake {
            self.mixed[i] = false;
            self.blocked[i] = false;
        }
        for &(p, _) in &self.current {
            let (i, j) = (b.shapes[p.0].body, b.shapes[p.1].body);
            if mobile(i) && mobile(j) { regions.join(i, j); }
        }
        for &(p, _) in &self.current {
            let (a, c) = (&b.shapes[p.0], &b.shapes[p.1]);
            let root = regions.root(if mobile(a.body) { a.body } else { c.body });
            self.mixed[root] |= mixed(p);
            // Coincident centres (e.g. a detached root and torso) have
            // no impact direction. Keep the whole island on normal rows.
            self.blocked[root] |= mobile(a.body) && mobile(c.body) && a.pose.pos == c.pose.pos;
            for shape in [a, c] {
                let id = shape.body;
                let meta = &b.meta[id];
                self.blocked[root] |= !matches!(shape.shape, Shape::Box { .. } | Shape::Ball { .. })
                    || if mobile(id) {
                        meta.held || meta.constrained && !meta.driven_rate.slider || meta.driven_rate.ceiling == Some(0)
                            || meta.parts.len() != 1 || meta.shapes.len() != 1 || shape.pose.pos != b.pos[id]
                    } else {
                        b.velocity.linear[id] != Vec3::ZERO || b.velocity.spin[id] != Vec3::ZERO
                    };
            }
        }
        for &i in &b.awake {
            let root = regions.root(i);
            let rate = &mut b.meta[i].driven_rate;
            rate.coupled = self.mixed[root] && !self.blocked[root];
            self.shared |= rate.coupled;
            if rate.coupled && rate.ceiling.is_none() {
                rate.ceiling = Some(4);
                driven.push(i);
            }
        }
    }

    /// A correction can interrupt a coarse impact. The partners still
    /// touching share the extra start, but only the promoted body retains
    /// the higher rate after separation.
    pub fn synchronize(&mut self, b: &mut Bodies, driven: &[usize], tick: usize, slice: usize) -> bool {
        let mut changed = false;
        if self.spheres {
            for (p, cache) in &self.current {
                let (a, c) = (&b.shapes[p.0], &b.shapes[p.1]);
                let (Shape::Ball { r }, Shape::Ball { r: s }) = (&a.shape, &c.shape) else { continue };
                let (fast, slow) = if b.meta[a.body].stride < b.meta[c.body].stride { (a.body, c.body) } else { (c.body, a.body) };
                let (f, m) = (&b.meta[fast], &b.meta[slow]);
                if !f.single_pair || !m.single_pair || f.stride >= m.stride || f.clock().starting(tick).is_none()
                    || f.driven_rate.ceiling != Some(4) || m.driven_rate.ceiling != Some(4)
                    || f.driven_rate.coupled || m.driven_rate.coupled { continue; }
                // An interrupted impact resamples both poses. At each
                // following fine start the other sphere borrows just
                // this interval if the pair actually overlaps again.
                let (x, _) = b.intermediate_pose(fast, slice);
                let (y, _) = b.intermediate_pose(slow, slice);
                if x.distance_squared(y) >= (r + s) * (r + s) { continue; }
                let stride = f.stride;
                if cache.len != 0 && f.through > slice { b.meta[slow].driven_rate.proxy_stride = stride as u8; }
                // This start is borrowed for the current interval. The
                // preceding gaps still belong to the slower clock.
                b.meta[slow].through = b.meta[slow].through.max(slice);
                b.meta[slow].stride = stride;
                changed = true;
            }
        }
        if !self.shared || self.current.is_empty() { return changed; }
        let groups = &mut self.regions;
        for &i in driven {
            groups.activate(i);
            groups.stride[i] = b.meta[i].stride;
        }
        // Include equal-rate edges: a third body can bring an entire
        // touching chain into the current start. A nonempty cache alone
        // is not evidence that the shapes are still in contact.
        for (p, cache) in &self.current {
            let (a, c) = (&b.shapes[p.0], &b.shapes[p.1]);
            let (i, j) = (a.body, c.body);
            if !b.meta[i].driven_rate.coupled || !b.meta[j].driven_rate.coupled { continue; }
            let (slow, fast) = if b.meta[i].stride > b.meta[j].stride { (i, j) } else { (j, i) };
            let borrowed = b.meta[slow].stride > b.meta[fast].stride && b.meta[fast].clock().starting(tick).is_some();
            // If both ends are still in the same coarse solve, a third
            // part interrupting it carries the original point rows too.
            if cache.len > 0 && b.meta[i].through > slice && b.meta[i].through == b.meta[j].through
                && b.meta[i].stride == b.meta[j].stride && b.meta[i].clock().starting(tick).is_none() {
                groups.join(i, j);
                continue;
            }
            if borrowed && cache.len != 0 && b.meta[fast].last_pose_dt > 1.0 / 240.0 {
                b.meta[slow].driven_rate.proxy_stride = b.meta[fast].stride as u8;
            }
            let pose = |id, local| {
                let (pos, q) = b.intermediate_pose(id, slice);
                Pose { pos, rot: glam::Mat3::from_quat(q) }.compose(local)
            };
            let mut hit = Manifold::default();
            if !super::collide::collide(&a.shape, &pose(i, a.from_body), &c.shape, &pose(j, c.from_body), 0.0, &mut hit)
                || hit.len == 0 { continue; }
            if borrowed && cache.len == 0 {
                b.meta[slow].driven_rate.promote = true;
            }
            groups.join(i, j);
        }
        for &i in driven {
            let root = groups.root(i);
            let stride = groups.stride[root];
            if b.meta[i].stride != stride && tick.is_multiple_of(stride) {
                changed = true;
                if b.meta[i].through > slice && (b.meta[i].driven_rate.promote || b.meta[i].driven_rate.proxy_stride == 0) {
                    b.meta[i].driven_rate.interrupted_width = b.meta[i].stride as u8;
                }
                b.meta[i].through = b.meta[i].through.max(slice);
                b.meta[i].stride = stride;
            }
        }
        changed
    }

    pub fn pairs(&mut self, pairs: &[Pair]) {
        if pairs.len() == self.current.len() && pairs.iter().zip(&self.current).all(|(p, (c, _))| *p == *c) {
            return;
        }
        self.shared = false;
        self.spheres = false;
        std::mem::swap(&mut self.current, &mut self.previous);
        self.current.clear();
        self.current.reserve(pairs.len());
        let mut i = 0;
        let prev_len = self.previous.len();
        for &pair in pairs {
            while i < prev_len && self.previous[i].0 < pair { i += 1; }
            let cache = if i < prev_len && self.previous[i].0 == pair {
                self.previous[i].1
            } else {
                Cache::default()
            };
            self.current.push((pair, cache));
        }
    }

    /// A scripted translation can leave a loaded face or edge in contact.
    /// Discard the warm impulses on rotation or actual separation.
    pub fn discard_reframed(&mut self, bodies: &Bodies) {
        self.current.retain(|(pair, cache)| [pair.0, pair.1].into_iter().all(|index| {
            let s = &bodies.shapes[index];
            !bodies.meta[s.body].reframe || bodies.inv_mass[s.body] == 0.0
                && cache.len >= 2 && cache.face_dt > 0.0 && (cache.normal.y.abs() == 1.0 || cache.underside)
                && s.pose.rot.y_axis == Vec3::Y
        }));
        self.previous.clear();
    }

    pub fn invalidate(&mut self, shapes: std::ops::Range<usize>) {
        if shapes.is_empty() || self.current.is_empty() { return; }
        if self.invalid.len() < shapes.end { self.invalid.resize(shapes.end, false); }
        for i in shapes {
            if !self.invalid[i] { self.invalid[i] = true; self.touched.push(i); }
        }
    }

    pub fn finish_edits(&mut self) {
        if self.touched.is_empty() { return; }
        let removed = |i| self.invalid.get(i).copied().unwrap_or(false);
        self.current.retain(|(pair, _)| !removed(pair.0) && !removed(pair.1));
        for i in self.touched.drain(..) { self.invalid[i] = false; }
    }
}
