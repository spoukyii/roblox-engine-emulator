//! What the crate `motion` has of `world::physics::humanoid::walk::tick`, which itself is in `kinds`

use super::*;
use crate::in_engine::State;
use crate::world::physics::Substep;
use crate::world::physics::body::Bodies;
use crate::world::physics::rows::Row;
use glam::Vec3;
use super::super::Controllers;
use super::super::RUNNING;
use super::super::axis;
use super::super::supported_spin;
use super::super::suspension;
use super::super::torque;

pub(crate) fn solve(state: &State, b: &mut Bodies, rows: &mut [Row], tick: Substep,
    ordinary: impl FnOnce(&mut Bodies, &mut [Row])) {
    let Some(handle) = &state.humanoids.control else { return ordinary(b, rows) };
    let mut controls = handle.borrow_mut();
    if crate::testing::on() && let Some((id, name, samples)) = &mut controls.walkers.reads { samples.push(state.dom.part_frame(*id, *name)); }
    solve_rows(&mut controls, b, rows, tick, ordinary);
    // Use the final spring velocity for the full position interval. A new
    // contact takes precedence over independent suspension timing.
    for advance in controls.advances.drain(..) {
        let i = advance.body;
        if b.meta[i].contact { continue; }
        if let Some(velocity) = advance.linear {
            b.velocity.linear[i] = velocity;
            b.correction.linear[i] += velocity * (advance.width as f32 - 1.0);
        }
        if let Some(yaw) = advance.yaw {
            // Entering free motion reads the last supported rotation
            // through a normalized quaternion, once at launch.
            if advance.launch { b.orientation(i, b.rot[i]); }
            b.velocity.spin[i] = Vec3::Y * yaw;
            b.meta[i].yaw_width = Some(advance.width);
        }
    }
    let Controllers { rigs, walkers: batch, .. } = &mut *controls;
    if !batch.slices.selected.is_empty() { batch.slices.finish(b, rigs, state.sched.frame, batch.check); }
}

// A staged body is held through emission and has no motor rows here. Other
// rigs can still have independent rows, even if a script changed their pose.
fn solve_rows(controls: &mut Controllers, b: &mut Bodies, rows: &mut [Row], tick: Substep,
    ordinary: impl FnOnce(&mut Bodies, &mut [Row])) {
    let Controllers { rigs, steady, translation, walkers: batch, .. } = controls;
    if !batch.enabled || rigs.is_empty() || rows.is_empty() || steady.ordinary_rows() || translation.enabled {
        return ordinary(b, rows);
    }
    let Ticks { spans, solved } = &mut batch.ticks;
    spans.clear();
    spans.resize(b.meta.len(), Span::default());
    solved.clear();
    for (index, row) in rows.iter().enumerate() {
        let [a, d] = row.bodies;
        if a >= spans.len() || d >= spans.len() { return ordinary(b, rows); }
        spans[a].include(index);
        if a != d { spans[d].include(index); }
    }
    for (index, r) in rigs.iter().enumerate() {
        let Some(i) = r.binding.body.filter(|&i| b.live(i)) else { continue };
        let m = &b.meta[i];
        if r.drive.state != RUNNING || !r.drive.rotates || !r.feedback.ground || r.drive.walk.scaled() == Vec3::ZERO
            || !m.valid || !m.prepared || !m.near || m.held || m.contact || m.pair_epoch == b.pair_epoch
            || m.clock().starting(tick.index) != Some(1) { continue; }
        if let Some(result) = spans[i].solve(b, i, r, rows) {
            solved.push(result);
            if let Some(stats) = &mut batch.stats && !std::mem::replace(&mut stats.seen[index], true) { stats.direct += 1; }
        }
    }
    if !batch.check {
        // The general solver ignores held endpoints. No contact or foreign
        // row refers to one of these, and the hold ends before integration.
        for result in solved.iter() { b.meta[result.body].held = true; }
    }
    ordinary(b, rows);
    for result in solved.iter() {
        let i = result.body;
        if batch.check {
            assert_eq!(b.velocity.linear[i].to_array().map(f32::to_bits), result.linear.to_array().map(f32::to_bits), "walk linear {i} tick {}", tick.index);
            assert_eq!(b.velocity.spin[i].to_array().map(f32::to_bits), result.spin.to_array().map(f32::to_bits), "walk spin {i} tick {}", tick.index);
        } else {
            b.meta[i].held = false;
            b.meta[i].constrained = true;
            b.meta[result.support].constrained = true;
            b.velocity.linear[i] = result.linear;
            b.velocity.spin[i] = result.spin;
        }
    }
    batch.direct_ticks += solved.len();
}

/// Methods of `Span` that need what only this crate and those above it have
pub(crate) trait SpanInMotion: ::core::marker::Sized {
    fn solve(self, b: &Bodies, i: BodyId, rig: &super::super::Rig, rows: &[Row]) -> Option<Solved>;
}

impl SpanInMotion for Span {
    fn solve(self, b: &Bodies, i: BodyId, rig: &super::super::Rig, rows: &[Row]) -> Option<Solved> {
        // All rows on this endpoint must be this rig's. A motor contains one
        // support row, up to two traction rows, optional tilt rows and yaw.
        if !(2..=6).contains(&self.count) { return None; }
        let block = rows.get(self.start..self.start + self.count)?;
        let support = block[0].bodies[0];
        let inv = b.inv_mass[i];
        if b.meta[i].world != b.meta[support].world || b.meta[support].held || !b.meta[support].anchored || b.velocity.linear[support] != Vec3::ZERO || b.velocity.spin[support] != Vec3::ZERO
            || !inv.is_normal() || inv <= 0.0 || rig.floor_part.and_then(|id| b.find(id)) != Some(support) { return None; }
        let mut linear = b.velocity.linear[i];
        let mut spin = b.velocity.spin[i];
        let mut target = Vec3::ZERO;
        let mut axes = 0;
        for (index, row) in block.iter().enumerate() {
            if row.mechanism != Some(rig.id) || !row.valid() || row.position_target.is_some() || row.compliance != 0.0
                || row.impulse != 0.0 || row.magnitude_axes != 1 { return None; }
            let equality = row.max_impulse == f32::INFINITY && row.min_impulse == f32::NEG_INFINITY;
            if row.bodies == [support, i] {
                let j = row.jacobian[1];
                if axes != 0 || j.angular != Vec3::ZERO { return None; }
                if index == 0 && j.linear == Vec3::Y && equality {
                    spin = supported_spin(spin, linear.y, row.target, inv)?;
                    linear.y = suspension(linear.y, row.target, inv);
                } else if row.max_impulse.is_finite() && row.min_impulse == -row.max_impulse {
                    if j.linear == Vec3::X { linear.x = axis(linear.x, row.target, inv, row.max_impulse); }
                    else if j.linear == Vec3::Z { linear.z = axis(linear.z, row.target, inv, row.max_impulse); }
                    else { return None; }
                } else { return None; }
            } else if row.bodies == [i, i] && equality && axes < 3 {
                let j = row.jacobian[0];
                // The emitter can elide both tilt rows once the principal
                // axis is exactly upright. A yaw impulse then has no X/Z
                // response, so both missing targets are still zero.
                if axes == 0 && j.angular == Vec3::Y && spin.with_y(0.0) == Vec3::ZERO
                    && b.inv_inertia[i].y_axis.with_y(0.0) == Vec3::ZERO { axes = 2; }
                if j.linear != Vec3::ZERO || j.angular != [Vec3::X, Vec3::Z, Vec3::Y][axes] { return None; }
                target[[0, 2, 1][axes]] = row.target;
                axes += 1;
            } else { return None; }
        }
        if axes != 3 { return None; }
        let spin = torque(spin, b.inv_inertia[i], target);
        (linear.is_finite() && spin.is_finite()).then_some(Solved { body: i, support, linear, spin })
    }
}
