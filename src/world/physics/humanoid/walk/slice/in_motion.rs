//! What the crate `motion` has of `world::physics::humanoid::walk::slice`, which itself is in `engine`

use super::*;
use crate::world::physics::humanoid::walk::slice::in_services::RunnerInServices as _;
use crate::world::physics::humanoid::walk::slice::in_services::SlicesInServices as _;
use super::super::Controllers;
use super::super::H;
use super::super::Physics;
use super::super::State;
use super::super::Step;
use super::super::motion;
use super::super::torque;

pub(crate) fn stage(scene: &mut Physics, state: &State, frame: Frame<'_>, sleep_changed: bool) {
    let Some(handle) = &state.humanoids.control else { return };
    if frame.air.is_some() || !scene.sources.only_source() || !scene.bodies.drive_samples.is_empty() { return; }
    let mut controls = handle.borrow_mut();
    let Controllers { rigs, steady, translation, walkers: batch, activity, .. } = &mut *controls;
    if !batch.enabled || batch.pending && batch.mixed.held == 0 || steady.ordinary_rows() || translation.enabled || !batch.per_slice { return; }
    let b = &mut scene.bodies;
    if rigs.is_empty() || sleep_changed && !batch.loose { return; }
    let loose = rigs.len() != b.awake.len() || rigs.len() != activity.awake.len()
        || b.awake.iter().any(|&i| activity.only_rider(i).is_none())
        || b.meta.iter().any(|m| m.valid && !m.anchored && !m.prepared);
    if loose && (!batch.loose || rigs.iter().any(|r| r.drive.state != super::super::super::DEAD
        && r.binding.body.is_none_or(|i| activity.only_rider(i) != Some(r.id)))) { return; }
    let slices = &mut batch.slices;
    let Some(can_wake) = slices.separate(b, rigs, loose, frame, &batch.mixed) else { return };
    let mut step = Step { state, b, frame, decay: motion::turn_decay(H), platform: None, turned: batch.turned, adaptive: translation.adaptive() };
    let slice = frame.schedule.slice;
    slices.goals.clear();
    for (index, r) in rigs.iter_mut().enumerate() {
        // Column::new validated the binding and body. Between separation
        // and selection Step holds only shared body access. No gather,
        // rebind or wake can occur until this loop has finished.
        let Lane::Open(part) = slices.lanes[index] else { continue };
        let Some(mut runner) = step.ready(index, r, Some(part)) else { continue };
        let Some(goal) = step.targets::<true, false>(&mut runner, slice) else { continue };
        if !scene.broad.isolated(runner.region, runner.platform) { continue; }
        if can_wake {
            // A sleeping support might be woken by another motor. Supply only
            // this tick's observation. Motors::emit still writes every row and
            // gather sees every body, even if a new contact changes the solve.
            if let Some(stats) = &mut batch.stats { stats.observations += 1; }
            r.first_observation = runner.observation(b, r).map(|floor| (floor, None));
            continue;
        }
        slices.selected.push((index, runner.motion));
        slices.goals.push(goal);
    }
    slices.solve(&step, batch.packed);
    for (index, w) in &slices.selected {
        slices.lanes[*index] = Lane::Direct(w.floor);
        if !batch.check { b.meta[w.body].held = true; }
        if let Some(stats) = &mut batch.stats && !std::mem::replace(&mut stats.seen[*index], true) { stats.direct += 1; }
    }
    if crate::testing::on() { slices.count += slices.selected.len(); }
    batch.direct_ticks += slices.selected.len();
}

/// Methods of `Slices` that need what only this crate and those above it have
pub(crate) trait SlicesInMotion: ::core::marker::Sized {
    fn solve(&mut self, step: &Step<'_>, packed: bool);
}

impl SlicesInMotion for Slices {
    fn solve(&mut self, step: &Step<'_>, packed: bool) {
        let inverse = |w: &Walk| step.b.inv_inertia[w.body];
        let mut start = 0;
        if packed {
            for group in self.selected.as_chunks_mut::<4>().0 {
                let spins = super::super::angular::torques(group.each_ref().map(|(_, w)| inverse(w)),
                    group.each_ref().map(|(_, w)| w.spin), std::array::from_fn(|i| self.goals[start + i]));
                for ((_, w), spin) in group.iter_mut().zip(spins) { w.spin = spin; }
                start += 4;
            }
        }
        for ((_, w), goal) in self.selected[start..].iter_mut().zip(&self.goals[start..]) {
            w.spin = torque(w.spin, inverse(w), *goal);
        }
        for (_, w) in &mut self.selected {
            if let Some(speed) = w.yaw { w.spin = glam::Vec3::Y * speed; }
        }
        self.selected.retain(|(_, w)| w.spin.is_finite() && w.linear.is_finite());
    }
}
