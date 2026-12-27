#[allow(unused_imports)]
use r_engine::lua::globals::CallInSync as _;
#[allow(unused_imports)]
use r_engine::lua::shared_table::TrieInLualib as _;
#[allow(unused_imports)]
use r_engine::world::physics::terrain::RangesInMotion as _;
use super::*;

#[test]
fn rigid_physics_reports_a_coarse_impact_on_the_pairs_next_physical_start() {
    use super::super::{body::Collider, collide::{Pose, Shape}, contact::Material};
    let part = |index| InstanceId { index, generation: 1 };
    let mut bodies = Bodies::default();
    for (i, stride) in [1, 4].into_iter().enumerate() {
        let id = part(i as u32 + 1);
        let pose = Pose { pos: Vec3::Y * i as f32 * 1.125, ..Pose::IDENTITY };
        let mass = crate::world::gravity::Body { mass: 1.0, centre: pose.pos, inertia: glam::Mat3::IDENTITY };
        let body = bodies.add(part(3), &[id], mass, i == 0);
        bodies.meta[body].stride = stride;
        bodies.shapes.push(Collider { body, part: id, serial: id.index, entered: 0, shape: Shape::Ball { r: 0.5 }, floor_geometry: crate::world::physics::body::FloorGeometry::Collider, local: Pose::IDENTITY,
            from_body: Pose::IDENTITY, pose, part_index: i, centre: pose.pos, half: Vec3::splat(0.5), group: 0, mask: 0,
            collidable: true, can_touch: true, interested: true, deferred_mesh: false, material: Material::from_properties([1.0; 6]) });
    }
    let mut events = Events::new(&Reflection::shared().unwrap());
    let mut broad = Broad::default();
    let tick = |index| Some(Substep { index, dt: 1.0 / 240.0, gravity: Vec3::ZERO });
    broad.touch_pairs.push(Pair(0, 1));
    events.sample(&bodies, &broad, 78, TouchSample::Start, tick(312));
    bodies.shapes[1].pose.pos.y = 0.75;
    for fine in 313..316 { events.sample(&bodies, &broad, 78, TouchSample::Step, tick(fine)); }
    events.sample(&bodies, &broad, 78, TouchSample::Published, None);
    events.touches.finish(78, |_| true);
    assert!(events.touches.transitions.is_empty());
    events.sample(&bodies, &broad, 79, TouchSample::Start, tick(316));
    assert_eq!(events.touches.transitions, [(true, (part(1), part(2)), BOTH_ENDS)]);

    // A clipped, spinning pair can separate for a whole physical step
    // and land again before the callback publishes its last pose.
    events.sample(&bodies, &broad, 79, TouchSample::Published, None);
    events.touches.finish(79, |_| true);
    events.touches.transitions.clear();
    bodies.velocity.spin[1] = Vec3::Z;
    bodies.shapes[1].pose.pos.y = 1.125;
    events.sample(&bodies, &broad, 80, TouchSample::Start, tick(319));
    assert!(events.touches.transitions.is_empty());
    events.sample(&bodies, &broad, 80, TouchSample::Step, tick(320));
    bodies.shapes[1].pose.pos.y = 0.95;
    events.sample(&bodies, &broad, 80, TouchSample::Published, None);
    events.touches.finish(80, |_| true);
    assert_eq!(events.touches.transitions, [(false, (part(1), part(2)), BOTH_ENDS)]);
    events.sample(&bodies, &broad, 81, TouchSample::Start, tick(324));
    assert_eq!(events.touches.transitions[1], (true, (part(1), part(2)), BOTH_ENDS));
}

#[test]
fn rigid_physics_distinguishes_a_placed_overlap_from_an_incoming_impact() {
    let pair = (InstanceId { index: 4, generation: 1 }, InstanceId { index: 5, generation: 1 });
    let mut touches = TouchPairs::default();
    touches.observe(pair, 1, false, true, TouchSample::Start);
    touches.gap(pair, -0.1, 1, false, true, TouchSample::Published);
    touches.finish(1, |_| true);
    assert_eq!(touches.transitions, [(true, pair, BOTH_ENDS), (false, pair, BOTH_ENDS)]);

    touches.transitions.clear();
    touches.observe(pair, 4, false, true, TouchSample::Published);
    touches.finish(4, |_| true);
    assert!(touches.transitions.is_empty());
    touches.observe(pair, 5, false, true, TouchSample::Start);
    touches.gap(pair, -0.1, 5, false, true, TouchSample::Published);
    touches.finish(5, |_| true);
    assert_eq!(touches.transitions, [(true, pair, BOTH_ENDS)]);
    touches.finish(6, |_| false);
    assert_eq!(touches.transitions, [(true, pair, BOTH_ENDS), (false, pair, BOTH_ENDS)]);

    touches.transitions.clear();
    touches.observe(pair, 9, false, true, TouchSample::Start);
    touches.finish(9, |_| true);
    assert_eq!(touches.transitions, [(true, pair, BOTH_ENDS), (false, pair, BOTH_ENDS)]);

    touches.transitions.clear();
    touches.observe(pair, 10, false, true, TouchSample::Start);
    touches.observe(pair, 10, false, true, TouchSample::Published);
    touches.finish(10, |_| true);
    assert_eq!(touches.transitions, [(true, pair, BOTH_ENDS)]);
}

#[test]
fn a_sensor_exit_at_another_physical_start_precedes_publication() {
    let pair = (InstanceId { index: 4, generation: 1 }, InstanceId { index: 5, generation: 1 });
    for sample in [TouchSample::Step, TouchSample::Published] {
        let mut touches = TouchPairs::default();
        touches.observe(pair, 10, true, true, TouchSample::Start);
        touches.finish(10, |_| true);
        touches.transitions.clear();
        touches.observe(pair, 11, true, true, TouchSample::Start);
        touches.gap(pair, -0.1, 11, true, true, sample);
        touches.finish(11, |_| true);
        if sample == TouchSample::Published {
            assert!(touches.transitions.is_empty());
            touches.gap(pair, -0.2, 12, true, true, TouchSample::Start);
            touches.finish(12, |_| true);
        }
        assert_eq!(touches.transitions, [(false, pair, BOTH_ENDS)]);
    }
}

#[test]
fn a_rebound_can_separate_before_its_next_published_overlap() {
    let pair = (InstanceId { index: 2, generation: 1 }, InstanceId { index: 3, generation: 1 });
    let mut touches = TouchPairs::default();
    touches.observe(pair, 9, false, true, TouchSample::Step);
    touches.observe(pair, 9, false, true, TouchSample::Published);
    touches.finish(9, |_| true);
    touches.transitions.clear();
    touches.gap(pair, -f32::EPSILON, 10, false, true, TouchSample::Step);
    touches.observe(pair, 10, false, true, TouchSample::Published);
    touches.finish(10, |_| true);
    assert_eq!(touches.transitions, [(false, pair, BOTH_ENDS)]);
    touches.observe(pair, 11, false, true, TouchSample::Step);
    assert_eq!(touches.transitions.last(), Some(&(true, pair, BOTH_ENDS)));
}

#[test]
fn a_held_solid_contact_exits_at_the_next_physical_start() {
    let pair = (InstanceId { index: 2, generation: 1 }, InstanceId { index: 3, generation: 1 });
    let mut touches = TouchPairs::default();
    touches.observe(pair, 31, false, true, TouchSample::Step);
    touches.finish(31, |_| true);
    touches.transitions.clear();
    touches.hold_unstepped(32, |_| true);
    touches.finish(32, |_| true);
    assert!(touches.transitions.is_empty());
    touches.finish(33, |_| true);
    assert_eq!(touches.transitions, [(false, pair, BOTH_ENDS)]);
}

#[test]
fn changing_a_pivot_rechecks_only_its_resting_touch_pair() {
    let part = |index| InstanceId { index, generation: 1 };
    let (base, pivot, neighbour) = (part(1), part(2), part(3));
    let mut events = Events::new(&Reflection::shared().unwrap());
    events.interested.insert(base);
    events.touches.observe((base, pivot), 1, true, true, TouchSample::Start);
    events.touches.observe((base, neighbour), 1, true, true, TouchSample::Start);
    events.touches.finish(1, |_| false);
    events.touches.transitions.clear();
    // On re-enable the direct pivot drops out of signal sampling; its other neighbour stays asleep.
    events.pivot_changed(pivot, base);
    events.touches.finish(2, |_| false);
    assert_eq!(events.touches.transitions, [(false, (base, pivot), BOTH_ENDS)]);
    assert_eq!(events.changed_parts, [base]);
}

#[test]
fn rigid_physics_only_rechecks_awake_and_invalidated_touch_pairs() {
    let part = |index| InstanceId { index, generation: 1 };
    let (floor, a, b) = (part(8), part(3), part(12));
    let mut pairs = TouchPairs::default();
    pairs.observe((floor, a), 1, true, true, TouchSample::Start);
    pairs.observe((b, floor), 1, true, true, TouchSample::Start);
    pairs.finish(1, |_| false);
    assert!(pairs.check.is_empty());
    pairs.transitions.clear();
    pairs.check_part(b, false);
    pairs.observe((b, floor), 2, true, true, TouchSample::Start);
    pairs.finish(2, |p| p == b);
    assert_eq!(pairs.check.len(), 1);
    pairs.finish(3, |_| false);
    assert_eq!(pairs.transitions, [(false, (b, floor), BOTH_ENDS)]);
    pairs.transitions.clear();
    pairs.check_part(floor, false);
    pairs.finish(4, |_| false);
    assert_eq!(pairs.transitions, [(false, (floor, a), BOTH_ENDS)]);
    assert_eq!(pairs.free.len(), 2);
}
