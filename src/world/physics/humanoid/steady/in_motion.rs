//! What the crate `motion` has of `world::physics::humanoid::steady`, which itself is in `kinds`

use super::*;
use crate::in_engine::State;
use crate::world::physics::humanoid::steady::in_services::RiderInServices as _;
use glam::Vec3;
use super::super::super::broad::Broad;

/// Called after ordinary integration, so pending impulses have reached the bodies and
/// the actual solver has tested the floor once. Verification runs the remaining
/// ordinary substeps and compares every body's pose and velocities, including sleepers.
pub(crate) fn after_substep(state: &State, b: &mut Bodies, broad: &Broad, h: f32, substep: usize, steps: usize) -> bool {
    let Some(handle) = &state.humanoids.control else { return false };
    let mut controls = handle.borrow_mut();
    let super::super::Controllers { rigs, steady, .. } = &mut *controls;
    if steady.mode == Mode::Verify && substep + 1 == steps { steady.check(b); }
    if substep != 0 || steps <= 1 || steady.frame != Some(state.sched.frame)
        || steady.riders.is_empty() || steady.riders.len() != b.awake.len() || !broad.pairs.is_empty() || !broad.held.is_empty() || !broad.touch_pairs.is_empty() { return false; }
    let speed = b.velocity.linear[steady.riders[0].body];
    let remaining = steps - 1;
    if !steady.riders.iter().all(|rider| {
        let i = rider.body;
        let m = &b.meta[i];
        // A nonzero round-off velocity can still leave the vertical coordinate
        // unchanged. The ordinary step must reproduce both input bits in that case.
        m.prepared && m.valid && !m.invalid_rotation && m.stride == 1 && m.through == substep + 1
            && m.constrained && !m.contact && !m.held && !m.first
            && b.pos[i].y.to_bits() == m.start.y.to_bits()
            && b.rot[i] == m.start_rot && b.velocity.spin[i].to_array().map(f32::to_bits) == [0; 3]
            && m.last_spin.to_array().map(f32::to_bits) == [0; 3]
            && b.velocity.linear[i] == speed && speed.to_array().map(f32::to_bits) == m.last_linear.to_array().map(f32::to_bits)
            && b.correction.linear[i] == speed * (rider.width as f32 - 1.0) && b.correction.spin[i] == Vec3::ZERO
    }) { return false; }
    let rest = |width| match width {
        0 => (2.0 * h, remaining.div_ceil(2)),
        2 => (2.0 * h, remaining / 2),
        _ => (h, remaining),
    };
    broad.prepare_geometry(b);
    if !steady.riders.iter().all(|rider| {
        let (dt, n) = rest(rider.width);
        rider.has_runway(b, broad, dt, n)
    }) { return false; }
    if steady.mode == Mode::Verify {
        steady.expected.extend((0..b.pos.len()).map(|i| BodyState::read(b, i)));
        for rider in &steady.riders {
            let body = &mut steady.expected[rider.body];
            let (dt, n) = rest(rider.width);
            body.position = end_position(body.position, body.linear, dt, n);
        }
        return false;
    }
    for rider in &steady.riders {
        let i = rider.body;
        if let Some(rig) = rider.turning { rigs[rig].turning.skip_straight(remaining); }
        let (dt, n) = rest(rider.width);
        b.pos[i] = end_position(b.pos[i], b.velocity.linear[i], dt, n);
        b.meta[i].through = steps;
        b.place_shapes(i);
    }
    true
}
