#[allow(unused_imports)]
use r_engine::lua::globals::CallInSync as _;
#[allow(unused_imports)]
use r_engine::world::physics::terrain::RangesInMotion as _;
use super::*;
use crate::{InstanceId, world::{gravity::Body, physics::{body::Collider, broad::Broad, collide::{Pose, Shape}, contact::Material, sleep::Sleep}}};
use glam::Mat3;

#[test]
fn articulated_midpoint_block_conditions_kinetic_and_pose_axes_independently() {
    let world = InstanceId { index: 0, generation: 1 };
    let mut bodies = Bodies::default();
    for (index, mass, inertia) in [(1, 8.0, Vec3::new(1.0, 0.5, 0.25)), (2, 3.0, Vec3::ONE)] {
        bodies.add(world, &[InstanceId { index, generation: 1 }], Body { mass, centre: Vec3::ZERO, inertia: Mat3::from_diagonal(inertia) }, false);
    }
    let arm = 3.0 * Vec3::X;
    let bounds = [f32::NEG_INFINITY, f32::INFINITY];
    for (one_body, reaction) in [(true, false), (false, false), (false, true)] {
        let mut rows = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| {
            let mut row = if one_body {
                Row::single(0, Jacobian { linear: axis, angular: arm.cross(axis) }, 3.0, bounds)
            } else {
                let mut row = Row::point([0, 1], [arm, Vec3::ZERO], axis, 3.0, bounds);
                if !reaction { row.jacobian[1] = Jacobian::default(); }
                row
            };
            row.position_target = Some(-2.0);
            row
        });
        Row::use_midpoint_block(&mut rows);
        let mut block = rows.into_iter().enumerate().map(|(i, row)| (i + 1, ExternalEquation::new(row, &bodies, 1.0 / 240.0))).collect::<Vec<_>>();
        block[1].0 = 0;
        condition_midpoint_block(&mut block);
        assert!(block.iter().all(|(_, eq)| eq.softness == 0.0 && !eq.needs_joint_pose_mass()));
        block[1].0 = 2;
        condition_midpoint_block(&mut block);
        let added = if reaction { 1.0 / 3.0 } else { 0.0 };
        let added_pose = if reaction { 3.0f32.powf(-0.3) } else { 0.0 };
        let scale = 8.0f32.powf(0.7);
        let velocity_softness = 1e-5 * (18.125 + added);
        let position_softness = 0.001 * (scale * 1.025 + added_pose);
        for ((_, eq), rotation) in block.iter().zip([0.0, 36.0, 18.0]) {
            assert!(eq.needs_joint_pose_mass());
            assert!((eq.softness - velocity_softness).abs() < 1e-9);
            assert!((eq.pose_softness() - position_softness).abs() < 2e-9);
            let kinetic = 0.125 + rotation + added;
            let pose = scale * (0.125 + 0.05 * rotation) + added_pose;
            assert!((eq.mass * (kinetic + velocity_softness) - 1.0).abs() < 2e-6);
            assert!((eq.pose_mass().0 * (pose + position_softness) - 1.0).abs() < 2e-6);
        }
    }
}

#[test]
fn rigid_physics_vector_limit_invalidates_both_contact_ends_only_on_a_write() {
    let world = InstanceId { index: 0, generation: 1 };
    let mut bodies = Bodies::default();
    for index in 1..=2 {
        bodies.add(world, &[InstanceId { index, generation: 1 }],
            Body { mass: 1.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, false);
    }
    let mut equations = [(Vec3::X, 12.0), (Vec3::Y, 16.0)].map(|(axis, target)| {
        let row = Row::point([0, 1], [Vec3::ZERO; 2], axis, target, [-5.0, 5.0]);
        ExternalEquation::new(row, &bodies, 1.0 / 60.0)
    }).into_iter().enumerate().collect::<Vec<_>>();
    equations[0].1.row.magnitude_axes = 2;
    equations[1].1.row.magnitude_axes = 0;
    let mut blocks = Vec::new();
    prepare_impulse_blocks(&equations, &mut blocks);
    let mut versions = [0; 2];
    let mut clock = 0;
    assert!(sweep_external::<false>(&mut equations, &blocks, &mut bodies.velocity, false, Some((&mut versions, &mut clock))));
    let expected = Vec3::new(3.0, 4.0, 0.0);
    assert_eq!(bodies.velocity.linear[..], [-expected, expected]);
    assert!(versions.iter().all(|version| *version > 0));
    let written = (versions, clock);
    assert!(!sweep_external::<false>(&mut equations, &blocks, &mut bodies.velocity, false, Some((&mut versions, &mut clock))));
    assert_eq!((versions, clock), written);
}

#[test]
fn articulated_split_skips_unrepresentable_impulses_and_keeps_finite_caps() {
    let world = InstanceId { index: 0, generation: 1 };
    let part = InstanceId { index: 1, generation: 1 };
    let mut bodies = Bodies::default();
    bodies.add(world, &[part], Body { mass: 8.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, false);
    let mut row = Row::single(0, Jacobian { linear: Vec3::X, ..Jacobian::default() }, 0.0,
        [f32::NEG_INFINITY, f32::INFINITY]);
    row.position_target = Some(f32::MAX);
    let mut equation = ExternalEquation::new(row, &bodies, 1.0 / 60.0);
    assert!(!equation.solve_position(&mut bodies.correction));
    assert_eq!(bodies.correction.linear[0], Vec3::ZERO);
    assert_eq!(bodies.correction.spin[0], Vec3::ZERO);
    assert_eq!(equation.position_impulse, 0.0);

    equation.row.max_impulse = 2.0;
    assert!(equation.solve_position(&mut bodies.correction));
    assert_eq!(bodies.correction.linear[0], Vec3::X * 0.25);
    assert_eq!(bodies.velocity.linear[0], Vec3::ZERO);
}

#[test]
fn rigid_physics_normal_response_matches_the_measured_gravity_residual() {
    let gravity_step = -196.2 / 60.0;
    let before = -32.0;
    let after = contact_speed(before + gravity_step, gravity_step, 0.5);
    assert!((after - (0.4985 * 32.0 - 0.00327)).abs() < 3.4e-6);
    assert!((contact_speed(-32.0, 0.0, 0.0) + 0.03199959).abs() < 1e-6);
    assert!(contact_speed(-0.999, 0.0, 1.0) < 0.0);
    assert!((contact_speed(-1.0, 0.0, 1.0) - 0.998).abs() < 1e-6);
    let support = 0.001 * gravity_step / 0.999;
    assert!((contact_speed(support + gravity_step, gravity_step, 1.0) - support).abs() < 1e-8);
}

#[test]
fn rigid_physics_parallel_islands_match_a_serial_solve_with_a_shared_anchor() {
    let row_count = parallel::SOLVER_MIN_TOTAL_WORK / parallel::SOLVER_EXT_ROW_WORK + 128;
    let run = |threads| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        pool.install(|| {
            let mut bodies = Bodies::default();
            let mut rows = Vec::new();
            let mut point_starts = Vec::new();
            let world = InstanceId { index: 0, generation: 1 };
            for i in 0..=row_count {
                let part = InstanceId { index: i as u32 + 1, generation: 1 };
                bodies.add(world, &[part], Body { mass: 2.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, i == 0);
                if i == 0 { continue; }
                bodies.meta[i].prepared = true;
                let a = if i % 2 == 0 { i - 1 } else { 0 };
                let mut row = Row::point([a, i], [Vec3::Y, Vec3::Z], Vec3::X, 2.0, [-100.0, 100.0]);
                row.impulse = i as f32 * 0.001;
                rows.push(row);
                if i % 127 == 0 {
                    point_starts.push(rows.len());
                    for (mut pin, speed) in Row::pivot([a, i], [Vec3::Y, Vec3::Z]).into_iter().zip([3.0, -2.0, 1.0]) {
                        pin.mechanism = Some(part);
                        pin.position_target = Some(speed);
                        rows.push(pin);
                    }
                }
            }
            bodies.velocity.linear[0] = Vec3::X * 7.0;
            let mut islands = Islands::default();
            islands.begin(bodies.pos.len(), &bodies.awake);
            let mut solver = Solver::default();
            solver.step(&mut bodies, &mut Contacts::default(), &mut islands, &mut rows, &point_starts, Substep { index: 0, dt: 1.0 / 240.0, gravity: Vec3::ZERO });
            assert_eq!(bodies.velocity.linear[0], Vec3::X * 7.0);
            assert_ne!(bodies.correction.linear[127], Vec3::ZERO);
            if threads == 1 {
                assert_eq!(solver.parallel.last_batches, 0);
            } else {
                assert!(solver.parallel.last_batches >= 2);
            }
            (
                bodies.velocity.linear.iter().map(|v| v.to_array().map(f32::to_bits)).collect::<Vec<_>>(),
                bodies.velocity.spin.iter().map(|v| v.to_array().map(f32::to_bits)).collect::<Vec<_>>(),
                bodies.correction.linear.iter().map(|v| v.to_array().map(f32::to_bits)).collect::<Vec<_>>(),
                bodies.correction.spin.iter().map(|v| v.to_array().map(f32::to_bits)).collect::<Vec<_>>(),
                rows.iter().map(|r| r.impulse.to_bits()).collect::<Vec<_>>(),
            )
        })
    };
    let baseline = run(1);
    for threads in [2, 4, 8] {
        assert_eq!(baseline, run(threads), "solver mismatch at {threads} workers");
    }
}

#[test]
fn rigid_physics_512_uncoupled_rows_and_skewed_islands_stay_serial() {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(8).build().unwrap();
    pool.install(|| {
        // 512 uncoupled external rows (movers-grouped): must stay strictly serial.
        let mut bodies = Bodies::default();
        let world = InstanceId { index: 0, generation: 1 };
        let mut rows = Vec::new();
        for i in 0..192 {
            let part = InstanceId { index: i as u32 + 1, generation: 1 };
            bodies.add(world, &[part], Body { mass: 2.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, false);
            bodies.meta[i].prepared = true;
        }
        for i in 0..512 {
            let body = i % 192;
            rows.push(Row::single(body, Jacobian { linear: Vec3::X, angular: Vec3::ZERO }, 12.0, [-100.0, 100.0]));
        }
        let mut islands = Islands::default();
        islands.begin(bodies.pos.len(), &bodies.awake);
        let mut solver = Solver::default();
        solver.step(&mut bodies, &mut Contacts::default(), &mut islands, &mut rows, &[], Substep { index: 0, dt: 1.0 / 240.0, gravity: Vec3::ZERO });
        assert_eq!(solver.parallel.last_batches, 0);

        // Skewed islands: one 7,000-row chain (84k >= 80k total) + 12 tiny 1-row islands -> off-critical work too small -> serial.
        let mut bodies = Bodies::default();
        let mut rows = Vec::new();
        let chain_len = 7001;
        for i in 0..(chain_len + 12) {
            let part = InstanceId { index: i as u32 + 1, generation: 1 };
            bodies.add(world, &[part], Body { mass: 2.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, false);
            bodies.meta[i].prepared = true;
        }
        for i in 1..chain_len {
            rows.push(Row::point([i - 1, i], [Vec3::X, -Vec3::X], Vec3::X, 0.5, [-100.0, 100.0]));
        }
        for i in chain_len..(chain_len + 12) {
            rows.push(Row::single(i, Jacobian { linear: Vec3::Y, angular: Vec3::ZERO }, 1.0, [-50.0, 50.0]));
        }
        let mut islands = Islands::default();
        islands.begin(bodies.pos.len(), &bodies.awake);
        solver.step(&mut bodies, &mut Contacts::default(), &mut islands, &mut rows, &[], Substep { index: 0, dt: 1.0 / 240.0, gravity: Vec3::ZERO });
        assert_eq!(solver.parallel.last_batches, 0);
    });
}

#[test]
fn rigid_physics_parallel_narrowphase_and_broadphase_bit_identical_across_workers() {
    let run = |threads| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        pool.install(|| {
            let _step = parallel::begin_step();
            let mut bodies = Bodies::default();
            let world = InstanceId { index: 0, generation: 1 };
            let mat = Material::from_properties([0.7, 0.5, 0.2, 1.0, 1.0, 0.0]);
            // Static floor + 600 overlapping dynamic boxes + 40 resting boxes.
            let floor_part = InstanceId { index: 1, generation: 1 };
            let floor_id = bodies.add(world, &[floor_part], Body { mass: 1.0, centre: Vec3::new(0.0, -0.5, 0.0), inertia: Mat3::IDENTITY }, true);
            bodies.part_pose.push(Pose::IDENTITY);
            bodies.shapes.push(Collider {
                body: floor_id, part: floor_part, serial: floor_part.index, entered: 0, collidable: true, can_touch: true, interested: false,
                deferred_mesh: false,
                shape: Shape::Box { half: Vec3::new(200.0, 0.5, 200.0) },
                floor_geometry: super::super::body::FloorGeometry::Collider,
                local: Pose::IDENTITY, from_body: Pose::IDENTITY, pose: Pose { pos: Vec3::new(0.0, -0.5, 0.0), rot: Mat3::IDENTITY },
                part_index: 0, centre: Vec3::ZERO, half: Vec3::new(200.0, 0.5, 200.0), group: 1, mask: u32::MAX, material: mat,
            });
            bodies.part_shapes.push(0..1);
            bodies.meta[floor_id].shapes = 0..1;

            for idx in 0..640usize {
                let col = idx % 10;
                let row = (idx / 10) % 16;
                let layer = idx / 160;
                let pos = Vec3::new(col as f32 * 0.55, 0.45 + layer as f32 * 0.9, row as f32 * 0.9);
                let part = InstanceId { index: idx as u32 + 2, generation: 1 };
                let id = bodies.add(world, &[part], Body { mass: 1.0, centre: pos, inertia: Mat3::IDENTITY }, false);
                bodies.meta[id].prepared = true;
                bodies.velocity.linear[id] = Vec3::new(0.1 * (col as f32 - 10.0), -2.0, 0.05 * row as f32);
                let shape_idx = bodies.shapes.len();
                let part_idx = bodies.part_pose.len();
                bodies.part_pose.push(Pose::IDENTITY);
                let half = Vec3::splat(0.5);
                let shape = if idx % 17 == 0 { Shape::Wedge { half } } else { Shape::Box { half } };
                bodies.shapes.push(Collider {
                    body: id, part, serial: part.index, entered: 0, collidable: idx != 0 && idx != 2, can_touch: true, interested: idx <= 2,
                    deferred_mesh: false,
                    shape, local: Pose::IDENTITY, from_body: Pose::IDENTITY,
                    floor_geometry: super::super::body::FloorGeometry::Collider,
                    pose: Pose { pos, rot: Mat3::IDENTITY }, part_index: part_idx, centre: Vec3::ZERO, half,
                    group: 1, mask: if idx == 0 { 0 } else { u32::MAX }, material: mat,
                });
                bodies.part_shapes.push(shape_idx..shape_idx + 1);
                bodies.meta[id].shapes = shape_idx..shape_idx + 1;
            }
            let mut sleep = Sleep::default();
            sleep.reserve(bodies.pos.len());
            let mut sleep_islands = Islands::default();
            sleep_islands.begin(bodies.pos.len(), &bodies.awake);
            // Put the last 40 overlapping boxes into the resting tree so parallel broadphase
            // also exercises `resting.overlaps` and deterministic `wake` order.
            for id in (bodies.pos.len() - 40)..bodies.pos.len() {
                bodies.velocity.linear[id] = Vec3::ZERO;
                bodies.meta[id].last_linear = Vec3::ZERO;
                bodies.meta[id].contact = true;
                bodies.meta[id].quiet = 1.0;
            }
            let frame = crate::world::physics::rows::Schedule { first: 0, count: 4, slice: 0, frame_dt: 1.0 / 60.0 };
            assert!(sleep.finish(&mut bodies, &mut sleep_islands, frame, Vec3::ZERO));
            bodies.awake.retain(|&id| !sleep.sleeping(id));
            let mut broad = Broad::default();
            broad.topology(&bodies);
            broad.sleeping_changed(&bodies, &mut sleep);
            let sweep = |broad: &mut Broad, groups| broad.find(&bodies, 1.0 / 60.0, MARGIN, Some(Vec3::NEG_Y * 196.2), groups);
            sweep(&mut broad, None);
            assert!(broad.touch_pairs.is_empty());
            let solid = broad.pairs.clone();
            let waking = broad.wake.clone();
            let indices = |pairs: &[super::super::broad::Pair]| pairs.iter().map(|p| (p.0, p.1)).collect::<Vec<_>>();
            sweep(&mut broad, Some(false));
            let unrestricted = indices(&broad.touch_pairs);
            assert!(unrestricted.contains(&(0, 1)) && unrestricted.contains(&(0, 2)) && unrestricted.contains(&(0, 3)));
            sweep(&mut broad, Some(true));
            let restricted = indices(&broad.touch_pairs);
            assert!(!restricted.contains(&(0, 1)) && restricted.contains(&(0, 2)) && restricted.contains(&(0, 3)));
            assert!(solid == broad.pairs && waking == broad.wake);
            assert!(broad.pairs.contains(&super::super::broad::Pair(0, 2)));
            assert!(!broad.pairs.iter().any(|p| p.0 == 1 || p.1 == 1 || p.0 == 3 || p.1 == 3));
            assert!(broad.pairs.len() >= 1500);
            assert!(!broad.wake.is_empty());
            if threads == 1 {
                assert_eq!(broad.last_chunks, 0);
            } else {
                assert!(broad.last_chunks >= 2, "expected parallel broadphase at {threads} workers");
            }

            let mut contacts = Contacts::default();
            contacts.pairs(&broad.pairs);
            let mut islands = Islands::default();
            islands.begin(bodies.pos.len(), &bodies.awake);
            let mut solver = Solver::default();
            let mut rows = Vec::new();
            solver.step(&mut bodies, &mut contacts, &mut islands, &mut rows, &[], Substep { index: 0, dt: 1.0 / 240.0, gravity: Vec3::NEG_Y * 196.2 });
            if threads == 1 {
                assert_eq!(solver.narrow.last_chunks, 0);
            } else {
                assert!(solver.narrow.last_chunks >= 2, "expected parallel narrowphase at {threads} workers");
            }
            let pairs_bits: Vec<(usize, usize)> = broad.pairs.iter().map(|p| (p.0, p.1)).collect();
            let wake_bits = broad.wake.clone();
            let lin_bits: Vec<[u32; 3]> = bodies.velocity.linear.iter().map(|v| v.to_array().map(f32::to_bits)).collect();
            let spin_bits: Vec<[u32; 3]> = bodies.velocity.spin.iter().map(|v| v.to_array().map(f32::to_bits)).collect();
            let corr_bits: Vec<[u32; 3]> = bodies.correction.linear.iter().map(|v| v.to_array().map(f32::to_bits)).collect();
            let corr_spin_bits: Vec<[u32; 3]> = bodies.correction.spin.iter().map(|v| v.to_array().map(f32::to_bits)).collect();
            (pairs_bits, unrestricted, restricted, wake_bits, lin_bits, spin_bits, corr_bits, corr_spin_bits)
        })
    };
    let baseline = run(1);
    for threads in [2, 4, 8] {
        assert_eq!(baseline, run(threads), "parallel broad/narrow mismatch at {threads} workers");
    }
}

#[test]
fn rigid_physics_uncoupled_external_register_pass_is_bit_identical_to_full_pgs() {
    let world = InstanceId { index: 0, generation: 1 };
    let make = |conveyor: Vec3| {
        let mut bodies = Bodies::default();
        bodies.add(world, &[InstanceId { index: 1, generation: 1 }], Body { mass: 100.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, true);
        bodies.velocity.linear[0] = conveyor;
        bodies.velocity.spin[0] = if conveyor == Vec3::ZERO { Vec3::ZERO } else { Vec3::new(0.0, 0.25, 0.0) };
        let mut rows = Vec::new();
        for i in 1..=200 {
            let inertia = Mat3::from_cols(
                Vec3::new(3.0, 0.2, 0.0),
                Vec3::new(0.2, 2.5, -0.15),
                Vec3::new(0.0, -0.15, 4.0),
            );
            bodies.add(world, &[InstanceId { index: i as u32 + 1, generation: 1 }], Body { mass: 12.0 + (i % 5) as f32, centre: Vec3::new(i as f32 * 4.0, 3.0, 0.0), inertia }, false);
            bodies.meta[i].prepared = true;
            bodies.velocity.linear[i] = Vec3::new(14.5, -0.8, 0.3 * (i % 3) as f32);
            bodies.velocity.spin[i] = Vec3::new(0.1, -0.4, 0.05);
            let mut r0 = Row::point([0, i], [Vec3::new(i as f32 * 4.0, 0.0, 0.0), Vec3::new(0.0, -3.0, 0.0)], Vec3::Y, 0.2, [0.0, 500.0]);
            r0.impulse = 8.0;
            let mut r1 = Row::point([0, i], [Vec3::ZERO, Vec3::new(0.0, -2.5, 0.1)], Vec3::X, 16.0, [-30.0, 30.0]);
            r1.impulse = 1.25;
            let mut r2 = Row::point([0, i], [Vec3::ZERO, Vec3::new(0.1, -2.5, 0.0)], Vec3::Z, 0.0, [-30.0, 30.0]);
            r2.impulse = -0.5;
            let r3 = Row::single(i, Jacobian { linear: Vec3::ZERO, angular: Vec3::X }, 0.0, [-50.0, 50.0]);
            let mut r4 = Row::single(i, Jacobian { linear: Vec3::ZERO, angular: Vec3::Y }, 0.6, [-12.0, 12.0]);
            r4.impulse = 0.2;
            let r5 = Row::single(i, Jacobian { linear: Vec3::ZERO, angular: Vec3::Z }, 0.0, [-50.0, 50.0]);
            rows.extend([r0, r1, r2, r3, r4, r5]);
        }
        (bodies, rows)
    };

    for conveyor in [Vec3::ZERO, Vec3::new(5.0, 0.0, -2.0)] {
        let (mut fast_bodies, mut fast_rows) = make(conveyor);
        let (mut ref_bodies, mut ref_rows) = make(conveyor);
        let mut islands = Islands::default();
        islands.begin(fast_bodies.pos.len(), &fast_bodies.awake);
        let mut solver = Solver::default();
        solver.step(&mut fast_bodies, &mut Contacts::default(), &mut islands, &mut fast_rows, &[], Substep { index: 0, dt: 1.0 / 240.0, gravity: Vec3::ZERO });

        let mut eqs = Equations::default();
        for (index, row) in ref_rows.iter_mut().enumerate() {
            let mut constraint = *row;
            let [a, b] = constraint.bodies;
            if a == b {
                let [first, second] = constraint.jacobian;
                constraint.jacobian = [Jacobian { linear: first.linear + second.linear, angular: first.angular + second.angular }, Jacobian::default()];
            }
            eqs.external.push((index, ExternalEquation::new(constraint, &ref_bodies, 1.0 / 240.0)));
        }
        let mut ref_vel: Vec<BodyVel> = (0..ref_bodies.pos.len())
            .map(|i| BodyVel::from_vecs(ref_bodies.velocity.linear[i], ref_bodies.velocity.spin[i]))
            .collect();
        for (_, eq) in &eqs.external { eq.apply_packed(eq.row.impulse, &mut ref_vel); }
        for _ in 0..SWEEPS {
            for (_, eq) in &mut eqs.external { eq.solve_packed(&mut ref_vel); }
        }
        for ((dst_l, dst_s), src) in ref_bodies.velocity.linear.iter_mut().zip(&mut ref_bodies.velocity.spin).zip(&ref_vel) {
            *dst_l = src.lin.truncate();
            *dst_s = src.spin.truncate();
        }
        eqs.save(&mut Contacts::default(), &mut ref_rows);

        for i in 0..fast_bodies.pos.len() {
            assert_eq!(fast_bodies.velocity.linear[i].to_array().map(f32::to_bits), ref_bodies.velocity.linear[i].to_array().map(f32::to_bits));
            assert_eq!(fast_bodies.velocity.spin[i].to_array().map(f32::to_bits), ref_bodies.velocity.spin[i].to_array().map(f32::to_bits));
        }
        for (got, want) in fast_rows.iter().zip(&ref_rows) {
            assert_eq!(got.impulse.to_bits(), want.impulse.to_bits());
        }
    }
}

#[test]
fn rigid_physics_manifold_simd_and_pair_gate_match_scalar_ungated_pgs_bit_for_bit() {
    let world = InstanceId { index: 0, generation: 1 };
    #[derive(Clone, Copy)]
    enum BuildMode {
        Scalar,
        #[cfg(target_arch = "x86_64")]
        Sse2,
        #[cfg(target_arch = "x86_64")]
        Avx2,
    }
    let build_scene = |mode: BuildMode| {
        let mut bodies = Bodies::default();
        bodies.add(world, &[InstanceId { index: 1, generation: 1 }], Body { mass: 100.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, true);
        bodies.add(world, &[InstanceId { index: 2, generation: 1 }], Body { mass: 100.0, centre: Vec3::new(0.0, 0.0, 10.0), inertia: Mat3::IDENTITY }, true);
        bodies.add(world, &[InstanceId { index: 3, generation: 1 }], Body { mass: 100.0, centre: Vec3::new(0.0, 5.0, 0.0), inertia: Mat3::IDENTITY }, true);
        bodies.velocity.linear[1] = Vec3::new(4.0, 0.0, -1.5);
        for i in 3..63 {
            let inertia = Mat3::from_cols(
                Vec3::new(1.5, 0.1, 0.0),
                Vec3::new(0.1, 2.0, -0.05),
                Vec3::new(0.0, -0.05, 1.2),
            );
            bodies.add(
                world,
                &[InstanceId { index: i as u32 + 1, generation: 1 }],
                Body { mass: 2.0 + (i % 4) as f32 * 0.5, centre: Vec3::new(i as f32 * 0.6, 1.5, 0.0), inertia },
                false,
            );
            bodies.meta[i].prepared = true;
            if i < 13 {
                bodies.velocity.linear[i] = Vec3::new(2.5 - i as f32 * 0.2, -0.4, 0.1 * (i % 3) as f32);
                bodies.velocity.spin[i] = Vec3::new(0.0, 0.0, -0.8);
            } else {
                bodies.velocity.linear[i] = Vec3::new(0.0, -0.8175, 0.0);
            }
        }
        let mut eqs = Equations::default();
        let dt = 1.0 / 240.0;
        let mut pair_id = 0usize;
        let emit = |pb: &PairBuild, bodies: &Bodies, m: &Manifold, warm: &[Impulse], out: &mut ContactOut<'_>| {
            match mode {
                BuildMode::Scalar => push_pair_points_general(pb, bodies, m, warm, out),
                #[cfg(target_arch = "x86_64")]
                BuildMode::Sse2 => push_pair_points(pb, bodies, m, warm, out, simd_isa::Avx2Support::sse2_only()),
                #[cfg(target_arch = "x86_64")]
                BuildMode::Avx2 => push_pair_points(pb, bodies, m, warm, out, simd_isa::Avx2Support::detect()),
            }
        };
        for i in 3..63 {
            let floor = if i % 10 == 0 { 1 } else { 0 };
            let normal = Vec3::Y;
            let t1 = normal.any_orthonormal_vector();
            let t2 = normal.cross(t1);
            let pb = PairBuild::new(&bodies, [floor, i], [normal, t1, t2], (0.75, 0.0), normal.dot(Vec3::NEG_Y * 196.2 * dt), RECOVERY, (dt, pair_id));
            pair_id += 1;
            let mut m = Manifold { normal, len: 4, ..Default::default() };
            let mut warm_pts = [Impulse::default(); 4];
            for (pt, (mp, wp)) in m.points.iter_mut().zip(&mut warm_pts).enumerate() {
                let sx = if pt & 1 == 0 { -0.15 } else { 0.15 };
                let sz = if pt & 2 == 0 { -0.2 } else { 0.2 };
                *mp = super::super::collide::ContactPoint {
                    pos: bodies.pos[i] + Vec3::new(sx, -1.5, sz),
                    depth: if i % 3 == 0 { 0.08 } else { 0.01 },
                    id: pt as u32,
                };
                if i >= 13 {
                    *wp = Impulse { feature: pt as u32, normal: 0.42, tangent: Vec3::new(0.01, 0.0, -0.02), ..Default::default() };
                }
            }
            let mut out = ContactOut {
                pairs: &mut eqs.pairs,
                pair_save: &mut eqs.pair_save,
                points: &mut eqs.points,
                pos_pairs: &mut eqs.pos_pairs,
                pos_points: &mut eqs.pos_points,
            };
            emit(&pb, &bodies, &m, &warm_pts, &mut out);

            if i % 7 == 0 {
                let normal = Vec3::NEG_Y;
                let t1 = normal.any_orthonormal_vector();
                let t2 = normal.cross(t1);
                let pb = PairBuild::new(&bodies, [i, 2], [normal, t1, t2], (0.5, 0.2), -normal.dot(Vec3::NEG_Y * 196.2 * dt), RECOVERY, (dt, pair_id));
                pair_id += 1;
                let mut m = Manifold { normal, len: 2, ..Default::default() };
                m.points[0] = super::super::collide::ContactPoint { pos: bodies.pos[i] + Vec3::new(-0.1, 1.5, 0.0), depth: 0.07, id: 10 };
                m.points[1] = super::super::collide::ContactPoint { pos: bodies.pos[i] + Vec3::new(0.1, 1.5, 0.0), depth: 0.02, id: 11 };
                let mut out = ContactOut {
                    pairs: &mut eqs.pairs,
                    pair_save: &mut eqs.pair_save,
                    points: &mut eqs.points,
                    pos_pairs: &mut eqs.pos_pairs,
                    pos_points: &mut eqs.pos_points,
                };
                emit(&pb, &bodies, &m, &[Impulse::default(); 2], &mut out);
            }

            if i + 1 < 63 {
                let normal = Vec3::new(0.96, 0.2, 0.196).normalize();
                let t1 = normal.any_orthonormal_vector();
                let t2 = normal.cross(t1);
                let pb = PairBuild::new(&bodies, [i, i + 1], [normal, t1, t2], (0.65, 0.1), 0.0, RECOVERY, (dt, pair_id));
                pair_id += 1;
                let mut m = Manifold { normal, len: 2, ..Default::default() };
                m.points[0] = super::super::collide::ContactPoint { pos: bodies.pos[i] + Vec3::new(0.15, 0.4, -0.1), depth: 0.06, id: 20 };
                m.points[1] = super::super::collide::ContactPoint { pos: bodies.pos[i] + Vec3::new(0.15, 0.4, 0.1), depth: 0.07, id: 21 };
                let mut out = ContactOut {
                    pairs: &mut eqs.pairs,
                    pair_save: &mut eqs.pair_save,
                    points: &mut eqs.points,
                    pos_pairs: &mut eqs.pos_pairs,
                    pos_points: &mut eqs.pos_points,
                };
                emit(&pb, &bodies, &m, &[Impulse::default(); 2], &mut out);
            }
        }
        let mut ext = Row::point([0, 7], [Vec3::ZERO, Vec3::Y], Vec3::X, 1.0, [-10.0, 10.0]);
        ext.impulse = 0.25;
        ext.position_target = Some(2.5);
        eqs.external.push((0, ExternalEquation::new(ext, &bodies, 1.0 / 240.0)));
        (bodies, eqs)
    };

    let (mut ref_bodies, mut ref_eqs) = build_scene(BuildMode::Scalar);
    #[cfg(target_arch = "x86_64")]
    let (mut opt_bodies, mut opt_eqs) = build_scene(BuildMode::Avx2);
    #[cfg(not(target_arch = "x86_64"))]
    let (mut opt_bodies, mut opt_eqs) = build_scene(BuildMode::Scalar);

    assert_eq!(opt_eqs.points.len(), ref_eqs.points.len());
    for (i, (g, w)) in opt_eqs.points.iter().zip(&ref_eqs.points).enumerate() {
        assert_eq!(g.n_ang_j_xy.to_array().map(f32::to_bits), w.n_ang_j_xy.to_array().map(f32::to_bits), "build pt {i} n_j");
        assert_eq!(g.n_ang_r_xy.to_array().map(f32::to_bits), w.n_ang_r_xy.to_array().map(f32::to_bits), "build pt {i} n_r");
        assert_eq!(g.n_ang_zr.to_array().map(f32::to_bits), w.n_ang_zr.to_array().map(f32::to_bits), "build pt {i} n_zr");
        assert_eq!(g.n_target.to_bits(), w.n_target.to_bits(), "build pt {i} n_target");
        assert_eq!(g.n_mass.to_bits(), w.n_mass.to_bits(), "build pt {i} n_mass");
        assert_eq!(g.t0_ang_j_xy.to_array().map(f32::to_bits), w.t0_ang_j_xy.to_array().map(f32::to_bits), "build pt {i} t0_j");
        assert_eq!(g.t1_ang_j_xy.to_array().map(f32::to_bits), w.t1_ang_j_xy.to_array().map(f32::to_bits), "build pt {i} t1_j");
        assert_eq!(g.t0_ang_r_xy.to_array().map(f32::to_bits), w.t0_ang_r_xy.to_array().map(f32::to_bits), "build pt {i} t0_r");
        assert_eq!(g.t1_ang_r_xy.to_array().map(f32::to_bits), w.t1_ang_r_xy.to_array().map(f32::to_bits), "build pt {i} t1_r");
        assert_eq!(g.t0_ang_zr.to_array().map(f32::to_bits), w.t0_ang_zr.to_array().map(f32::to_bits), "build pt {i} t0_zr");
        assert_eq!(g.t1_ang_zr.to_array().map(f32::to_bits), w.t1_ang_zr.to_array().map(f32::to_bits), "build pt {i} t1_zr");
        assert_eq!(g.t_mass.to_bits(), w.t_mass.to_bits(), "build pt {i} t_mass");
    }
    assert_eq!(opt_eqs.pos_points.len(), ref_eqs.pos_points.len());
    for (i, (g, w)) in opt_eqs.pos_points.iter().zip(&ref_eqs.pos_points).enumerate() {
        assert_eq!(g.bias.to_bits(), w.bias.to_bits(), "build pos pt {i} bias");
        assert_eq!(g.n_mass.to_bits(), w.n_mass.to_bits(), "build pos pt {i} n_mass");
    }

    opt_eqs.solve(
        &mut opt_bodies.velocity,
        &mut opt_bodies.correction,
        #[cfg(target_arch = "x86_64")]
        simd_isa::Avx2Support::detect(),
    );

    let mut ref_vel: Vec<BodyVel> = (0..ref_bodies.pos.len())
        .map(|i| BodyVel::from_vecs(ref_bodies.velocity.linear[i], ref_bodies.velocity.spin[i]))
        .collect();
    let mut ref_corr: Vec<BodyVel> = (0..ref_bodies.pos.len())
        .map(|i| BodyVel::from_vecs(ref_bodies.correction.linear[i], ref_bodies.correction.spin[i]))
        .collect();
    for (_, eq) in &ref_eqs.external { eq.apply_packed(eq.row.impulse, &mut ref_vel); }
    for pair in &ref_eqs.pairs {
        let s = pair.point_start as usize;
        apply_warm_pair(pair, &ref_eqs.points[s..s + pair.len as usize], &mut ref_vel);
    }
    for _ in 0..SWEEPS {
        for (_, eq) in &mut ref_eqs.external { eq.solve_packed(&mut ref_vel); }
        for pair in &ref_eqs.pairs {
            let s = pair.point_start as usize;
            solve_pair_general(pair, &mut ref_eqs.points[s..s + pair.len as usize], &mut ref_vel);
        }
    }
    for _ in 0..POSITION_SWEEPS {
        for (_, eq) in &mut ref_eqs.external { eq.solve_position_packed(&mut ref_corr); }
        let mut rest = ref_eqs.pos_points.as_mut_slice();
        for pair in &ref_eqs.pos_pairs {
            let (pts, tail) = rest.split_at_mut(pair.len as usize);
            rest = tail;
            solve_pos_pair_general(pair, pts, &mut ref_corr);
        }
    }
    for i in 0..ref_bodies.pos.len() {
        ref_bodies.velocity.linear[i] = ref_vel[i].lin.truncate();
        ref_bodies.velocity.spin[i] = ref_vel[i].spin.truncate();
        ref_bodies.correction.linear[i] = ref_corr[i].lin.truncate();
        ref_bodies.correction.spin[i] = ref_corr[i].spin.truncate();
    }

    for i in 0..opt_bodies.pos.len() {
        assert_eq!(opt_bodies.velocity.linear[i].to_array().map(f32::to_bits), ref_bodies.velocity.linear[i].to_array().map(f32::to_bits), "linear mismatch body {i}");
        assert_eq!(opt_bodies.velocity.spin[i].to_array().map(f32::to_bits), ref_bodies.velocity.spin[i].to_array().map(f32::to_bits), "spin mismatch body {i}");
        assert_eq!(opt_bodies.correction.linear[i].to_array().map(f32::to_bits), ref_bodies.correction.linear[i].to_array().map(f32::to_bits), "corr linear mismatch body {i}");
        assert_eq!(opt_bodies.correction.spin[i].to_array().map(f32::to_bits), ref_bodies.correction.spin[i].to_array().map(f32::to_bits), "corr spin mismatch body {i}");
    }
    for (i, (g, w)) in opt_eqs.points.iter().zip(&ref_eqs.points).enumerate() {
        assert_eq!(g.n_impulse.to_bits(), w.n_impulse.to_bits(), "pt {i} n_impulse");
        assert_eq!(g.t_impulse[0].to_bits(), w.t_impulse[0].to_bits(), "pt {i} t0");
        assert_eq!(g.t_impulse[1].to_bits(), w.t_impulse[1].to_bits(), "pt {i} t1");
    }
    for (i, (g, w)) in opt_eqs.pos_points.iter().zip(&ref_eqs.pos_points).enumerate() {
        assert_eq!(g.correction.to_bits(), w.correction.to_bits(), "pos pt {i} corr");
    }

    #[cfg(target_arch = "x86_64")]
    {
        let (sse_bodies, mut sse_eqs) = build_scene(BuildMode::Sse2);
        let mut sse_vel: Vec<BodyVel> = (0..sse_bodies.pos.len())
            .map(|i| BodyVel::from_vecs(sse_bodies.velocity.linear[i], sse_bodies.velocity.spin[i]))
            .collect();
        let mut sse_corr: Vec<BodyVel> = (0..sse_bodies.pos.len())
            .map(|i| BodyVel::from_vecs(sse_bodies.correction.linear[i], sse_bodies.correction.spin[i]))
            .collect();
        prepare_impulse_blocks(&sse_eqs.external, &mut sse_eqs.impulse_blocks);
        for (_, eq) in &sse_eqs.external { eq.apply_packed(eq.row.impulse, &mut sse_vel); }
        sse_eqs.prepare_versions(sse_vel.len());
        let mut vel_gs = GateState { gates: &mut sse_eqs.gates, body_ver: &mut sse_eqs.body_ver, ver: &mut sse_eqs.ver_counter };
        unsafe {
            simd_x86::sse2::solve_vel(&mut sse_eqs.external, &sse_eqs.impulse_blocks, &sse_eqs.pairs, &mut sse_eqs.points, &mut sse_vel, Some(&mut vel_gs));
        }
        let mut pos_gs = GateState { gates: &mut sse_eqs.pos_gates, body_ver: &mut sse_eqs.body_ver, ver: &mut sse_eqs.ver_counter };
        unsafe {
            simd_x86::sse2::solve_pos(&mut sse_eqs.external, &sse_eqs.pos_pairs, &mut sse_eqs.pos_points, &mut sse_corr, Some(&mut pos_gs));
        }
        for i in 0..sse_bodies.pos.len() {
            assert_eq!(sse_vel[i].lin.truncate().to_array().map(f32::to_bits), ref_bodies.velocity.linear[i].to_array().map(f32::to_bits), "sse2 linear body {i}");
            assert_eq!(sse_vel[i].spin.truncate().to_array().map(f32::to_bits), ref_bodies.velocity.spin[i].to_array().map(f32::to_bits), "sse2 spin body {i}");
            assert_eq!(sse_corr[i].lin.truncate().to_array().map(f32::to_bits), ref_bodies.correction.linear[i].to_array().map(f32::to_bits), "sse2 corr lin body {i}");
            assert_eq!(sse_corr[i].spin.truncate().to_array().map(f32::to_bits), ref_bodies.correction.spin[i].to_array().map(f32::to_bits), "sse2 corr spin body {i}");
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn rigid_physics_simd_matches_scalar_on_random_nan_denormals_and_edge_lengths() {
    let world = InstanceId { index: 0, generation: 1 };
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");

    struct Rng(u64);
    impl Rng {
        fn next_u32(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 32) as u32
        }
        fn f32_signed(&mut self, scale: f32) -> f32 {
            let u = (self.next_u32() as f32) * (1.0 / (u32::MAX as f32));
            (u * 2.0 - 1.0) * scale
        }
        fn vec3(&mut self, scale: f32) -> Vec3 {
            Vec3::new(self.f32_signed(scale), self.f32_signed(scale), self.f32_signed(scale))
        }
    }

    // Exact bit-equality for every non-NaN IEEE-754 value (+0.0, -0.0, subnormals, finite, +/-Inf);
    // when both sides are NaN, allow quiet-NaN sign/payload variation (e.g. VEX `vaddps` operand folding).
    let eq_f32 = |got: f32, want: f32, ctx: &str| {
        if got.is_nan() && want.is_nan() {
            return;
        }
        assert_eq!(got.to_bits(), want.to_bits(), "{ctx}: got={got:?} ({:#010x}) want={want:?} ({:#010x})", got.to_bits(), want.to_bits());
    };
    let eq_vec3 = |got: Vec3, want: Vec3, ctx: &str| {
        eq_f32(got.x, want.x, &format!("{ctx}.x"));
        eq_f32(got.y, want.y, &format!("{ctx}.y"));
        eq_f32(got.z, want.z, &format!("{ctx}.z"));
    };
    let eq_vec4 = |got: Vec4, want: Vec4, ctx: &str| {
        eq_f32(got.x, want.x, &format!("{ctx}.x"));
        eq_f32(got.y, want.y, &format!("{ctx}.y"));
        eq_f32(got.z, want.z, &format!("{ctx}.z"));
        eq_f32(got.w, want.w, &format!("{ctx}.w"));
    };

    let specials: [f32; 16] = [
        0.0,
        -0.0,
        f32::from_bits(1),           // smallest positive subnormal
        f32::from_bits(0x8000_0001), // smallest negative subnormal
        f32::from_bits(0x0040_0000), // mid positive subnormal
        f32::from_bits(0x8040_0000), // mid negative subnormal
        f32::MIN_POSITIVE,
        -f32::MIN_POSITIVE,
        1e-20,
        -1e-20,
        1e19,
        -1e19,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        f32::from_bits(0xFFC0_1234), // negative custom-payload qNaN
    ];

    let assert_eq_points = |label: &str, got: &[ContactPoint], want: &[ContactPoint]| {
        assert_eq!(got.len(), want.len(), "{label}: points len");
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            eq_vec4(g.n_ang_j_xy, w.n_ang_j_xy, &format!("{label} pt {i} n_j"));
            eq_vec4(g.n_ang_r_xy, w.n_ang_r_xy, &format!("{label} pt {i} n_r"));
            eq_vec4(g.n_ang_zr, w.n_ang_zr, &format!("{label} pt {i} n_zr"));
            eq_f32(g.n_target, w.n_target, &format!("{label} pt {i} n_target"));
            eq_f32(g.n_mass, w.n_mass, &format!("{label} pt {i} n_mass"));
            eq_f32(g.n_impulse, w.n_impulse, &format!("{label} pt {i} n_impulse"));
            eq_f32(g.n_softness, w.n_softness, &format!("{label} pt {i} n_softness"));
            eq_vec4(g.t0_ang_j_xy, w.t0_ang_j_xy, &format!("{label} pt {i} t0_j"));
            eq_vec4(g.t1_ang_j_xy, w.t1_ang_j_xy, &format!("{label} pt {i} t1_j"));
            eq_vec4(g.t0_ang_r_xy, w.t0_ang_r_xy, &format!("{label} pt {i} t0_r"));
            eq_vec4(g.t1_ang_r_xy, w.t1_ang_r_xy, &format!("{label} pt {i} t1_r"));
            eq_vec4(g.t0_ang_zr, w.t0_ang_zr, &format!("{label} pt {i} t0_zr"));
            eq_vec4(g.t1_ang_zr, w.t1_ang_zr, &format!("{label} pt {i} t1_zr"));
            eq_f32(g.t_mass, w.t_mass, &format!("{label} pt {i} t_mass"));
            eq_f32(g.t_softness, w.t_softness, &format!("{label} pt {i} t_softness"));
            eq_f32(g.t_impulse[0], w.t_impulse[0], &format!("{label} pt {i} t0"));
            eq_f32(g.t_impulse[1], w.t_impulse[1], &format!("{label} pt {i} t1"));
        }
    };

    let assert_eq_pos = |label: &str, got: &[PosPoint], want: &[PosPoint]| {
        assert_eq!(got.len(), want.len(), "{label}: pos_points len");
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            eq_vec4(g.n_ang_j_xy, w.n_ang_j_xy, &format!("{label} pos {i} n_j"));
            eq_vec4(g.n_ang_r_xy, w.n_ang_r_xy, &format!("{label} pos {i} n_r"));
            eq_vec4(g.n_ang_zr, w.n_ang_zr, &format!("{label} pos {i} n_zr"));
            eq_f32(g.bias, w.bias, &format!("{label} pos {i} bias"));
            eq_f32(g.n_mass, w.n_mass, &format!("{label} pos {i} n_mass"));
            eq_f32(g.correction, w.correction, &format!("{label} pos {i} corr"));
        }
    };

    let assert_eq_bodies = |label: &str, got: &[BodyVel], want: &[BodyVel]| {
        assert_eq!(got.len(), want.len(), "{label}: bodies len");
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            eq_vec3(g.lin.truncate(), w.lin.truncate(), &format!("{label} body {i} lin"));
            eq_vec3(g.spin.truncate(), w.spin.truncate(), &format!("{label} body {i} spin"));
            assert_eq!(g.lin.w.to_bits(), 0, "{label} body {i} lin.w padding must be +0.0");
            assert_eq!(g.spin.w.to_bits(), 0, "{label} body {i} spin.w padding must be +0.0");
        }
    };

    let run_case = |label: &str, bodies: &Bodies, pairs_spec: &[(PairBuild, Manifold, [Impulse; 4])], with_external: bool| {
        let build = |mode: u8| {
            let mut eqs = Equations::default();
            for (pb, m, warm_buf) in pairs_spec {
                let mut out = ContactOut {
                    pairs: &mut eqs.pairs,
                    pair_save: &mut eqs.pair_save,
                    points: &mut eqs.points,
                    pos_pairs: &mut eqs.pos_pairs,
                    pos_points: &mut eqs.pos_points,
                };
                let warm = &warm_buf[..m.len as usize];
                match mode {
                    0 => push_pair_points_general(pb, bodies, m, warm, &mut out),
                    1 => push_pair_points(pb, bodies, m, warm, &mut out, simd_isa::Avx2Support::sse2_only()),
                    _ => push_pair_points(pb, bodies, m, warm, &mut out, simd_isa::Avx2Support::detect()),
                }
            }
            if with_external && bodies.pos.len() >= 8 {
                let dt = 1.0 / 240.0;
                let mut ord = 0usize;
                let mut ext = Row::point([0, 3], [Vec3::ZERO, Vec3::new(0.2, -0.5, 0.3)], Vec3::X, 0.75, [-12.0, 12.0]);
                ext.impulse = 0.15;
                ext.position_target = Some(1.75);
                eqs.external.push((ord, ExternalEquation::new(ext, bodies, dt)));
                ord += 1;

                // Coupled 2D capped impulse block (hits radius clamp).
                let mut cap2 = [
                    Row::point([2, 4], [Vec3::new(0.4, -0.3, 0.1), Vec3::new(-0.2, 0.5, 0.0)], Vec3::X, 14.0, [-3.0, 3.0]),
                    Row::point([2, 4], [Vec3::new(0.4, -0.3, 0.1), Vec3::new(-0.2, 0.5, 0.0)], Vec3::Y, -11.0, [-3.0, 3.0]),
                ];
                cap2[0].magnitude_axes = 2;
                cap2[1].magnitude_axes = 0;
                cap2[0].impulse = 0.25;
                for r in cap2 {
                    eqs.external.push((ord, ExternalEquation::new(r, bodies, dt)));
                    ord += 1;
                }

                // 3D capped impulse block (stays inside radius -> free Mat3 inverse branch).
                let mut cap3 = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| {
                    Row::point([0, 5], [Vec3::ZERO, Vec3::new(0.15, -0.25, 0.35)], axis, 2.0, [-500.0, 500.0])
                });
                cap3[0].magnitude_axes = 3;
                cap3[1].magnitude_axes = 0;
                cap3[2].magnitude_axes = 0;
                for r in cap3 {
                    eqs.external.push((ord, ExternalEquation::new(r, bodies, dt)));
                    ord += 1;
                }

                // 3-axis conditioned midpoint block (exercises PositionResponse::Joint pose mass).
                let mut mid = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| {
                    let mut r = Row::point([2, 6], [Vec3::new(0.6, 0.0, 0.0), Vec3::new(-0.3, 0.2, 0.0)], axis, 1.5, [f32::NEG_INFINITY, f32::INFINITY]);
                    r.position_target = Some(-1.5);
                    r
                });
                Row::use_midpoint_block(&mut mid);
                for r in mid {
                    eqs.external.push((ord, ExternalEquation::new(r, bodies, dt)));
                    ord += 1;
                }
                condition_midpoint_block(&mut eqs.external);

                // Joint-pose-mass unilateral row (exercises apply_pose_packed without bilateral skip).
                let mut jpm = Row::point([3, 7], [Vec3::new(0.2, 0.4, 0.0), Vec3::new(-0.2, 0.0, 0.3)], Vec3::Z, 0.5, [-20.0, 20.0]);
                jpm.position_target = Some(0.9);
                let mut jpm_eq = ExternalEquation::new(jpm, bodies, dt);
                jpm_eq.use_joint_pose_mass();
                eqs.external.push((ord, jpm_eq));

                prepare_impulse_blocks(&eqs.external, &mut eqs.impulse_blocks);
            }
            eqs
        };

        let ref_built = build(0);
        let sse_built = build(1);
        assert_eq!(sse_built.pairs.len(), ref_built.pairs.len(), "{label} sse pairs len");
        assert_eq!(sse_built.pos_pairs.len(), ref_built.pos_pairs.len(), "{label} sse pos_pairs len");
        assert_eq_points(&format!("{label} build sse2"), &sse_built.points, &ref_built.points);
        assert_eq_pos(&format!("{label} build sse2"), &sse_built.pos_points, &ref_built.pos_points);
        if has_avx2 {
            let avx_built = build(2);
            assert_eq!(avx_built.pairs.len(), ref_built.pairs.len(), "{label} avx pairs len");
            assert_eq!(avx_built.pos_pairs.len(), ref_built.pos_pairs.len(), "{label} avx pos_pairs len");
            assert_eq_points(&format!("{label} build avx2"), &avx_built.points, &ref_built.points);
            assert_eq_pos(&format!("{label} build avx2"), &avx_built.pos_points, &ref_built.pos_points);
        }

        let init_vel = || -> Vec<BodyVel> {
            (0..bodies.pos.len())
                .map(|i| BodyVel::from_vecs(bodies.velocity.linear[i], bodies.velocity.spin[i]))
                .collect()
        };
        let init_corr = || -> Vec<BodyVel> {
            (0..bodies.pos.len())
                .map(|i| BodyVel::from_vecs(bodies.correction.linear[i], bodies.correction.spin[i]))
                .collect()
        };
        let to_unpacked = |v: &[BodyVel]| Velocities {
            linear: v.iter().map(|b| b.lin.truncate()).collect(),
            spin: v.iter().map(|b| b.spin.truncate()).collect(),
        };
        let from_unpacked = |u: &Velocities, v: &mut [BodyVel]| {
            for (dst, (&l, &s)) in v.iter_mut().zip(u.linear.iter().zip(&u.spin)) {
                *dst = BodyVel::from_vecs(l, s);
            }
        };

        // Reference oracle uses the unpacked `Velocities` `sweep_external` alongside general contact PGS.
        let mut ref_eqs = build(0);
        let mut ref_vel = init_vel();
        let mut ref_corr = init_corr();
        let mut ref_vel_u = to_unpacked(&ref_vel);
        for (_, eq) in &ref_eqs.external { eq.apply(eq.row.impulse, &mut ref_vel_u); }
        from_unpacked(&ref_vel_u, &mut ref_vel);
        for pair in &ref_eqs.pairs {
            let s = pair.point_start as usize;
            apply_warm_pair(pair, &ref_eqs.points[s..s + pair.len as usize], &mut ref_vel);
        }
        for sweep in 0..SWEEPS {
            let mut vel_u = to_unpacked(&ref_vel);
            let mut changed = sweep_external::<false>(&mut ref_eqs.external, &ref_eqs.impulse_blocks, &mut vel_u, sweep + 1 == SWEEPS, None);
            from_unpacked(&vel_u, &mut ref_vel);
            for pair in &ref_eqs.pairs {
                let s = pair.point_start as usize;
                changed |= solve_pair_general(pair, &mut ref_eqs.points[s..s + pair.len as usize], &mut ref_vel).0;
            }
            if !changed { break; }
        }
        for sweep in 0..POSITION_SWEEPS {
            let mut corr_u = to_unpacked(&ref_corr);
            let mut changed = sweep_external::<true>(&mut ref_eqs.external, &ref_eqs.impulse_blocks, &mut corr_u, sweep + 1 == POSITION_SWEEPS, None);
            from_unpacked(&corr_u, &mut ref_corr);
            let mut rest = ref_eqs.pos_points.as_mut_slice();
            for pair in &ref_eqs.pos_pairs {
                let (pts, tail) = rest.split_at_mut(pair.len as usize);
                rest = tail;
                changed |= solve_pos_pair_general(pair, pts, &mut ref_corr).0;
            }
            if !changed { break; }
        }

        for gated in [false, true] {
            let backends: &[u8] = if has_avx2 { &[0, 1, 2] } else { &[0, 1] };
            for &backend in backends {
                let name = match backend { 0 => "scalar_driver", 1 => "sse2", _ => "avx2" };
                let tag = format!("{label} {name} {}", if gated { "gated" } else { "ungated" });
                let mut eqs = build(backend);
                let mut vel = init_vel();
                let mut corr = init_corr();
                for (_, eq) in &eqs.external { eq.apply_packed(eq.row.impulse, &mut vel); }
                if gated { eqs.prepare_versions(vel.len().max(corr.len())); }
                let mut vel_gs = GateState { gates: &mut eqs.gates, body_ver: &mut eqs.body_ver, ver: &mut eqs.ver_counter };
                let vel_gate = gated.then_some(&mut vel_gs);
                match backend {
                    0 => { solve_vel_scalar(&mut eqs.external, &eqs.impulse_blocks, &eqs.pairs, &mut eqs.points, &mut vel, vel_gate); }
                    1 => unsafe { simd_x86::sse2::solve_vel(&mut eqs.external, &eqs.impulse_blocks, &eqs.pairs, &mut eqs.points, &mut vel, vel_gate); },
                    _ => unsafe { simd_x86::avx2::solve_vel(&mut eqs.external, &eqs.impulse_blocks, &eqs.pairs, &mut eqs.points, &mut vel, vel_gate); },
                }
                let mut pos_gs = GateState { gates: &mut eqs.pos_gates, body_ver: &mut eqs.body_ver, ver: &mut eqs.ver_counter };
                let pos_gate = gated.then_some(&mut pos_gs);
                match backend {
                    0 => { solve_pos_scalar(&mut eqs.external, &eqs.pos_pairs, &mut eqs.pos_points, &mut corr, pos_gate); }
                    1 => unsafe { simd_x86::sse2::solve_pos(&mut eqs.external, &eqs.pos_pairs, &mut eqs.pos_points, &mut corr, pos_gate); },
                    _ => unsafe { simd_x86::avx2::solve_pos(&mut eqs.external, &eqs.pos_pairs, &mut eqs.pos_points, &mut corr, pos_gate); },
                }
                assert_eq_bodies(&format!("{tag} vel"), &vel, &ref_vel);
                assert_eq_bodies(&format!("{tag} corr"), &corr, &ref_corr);
                assert_eq_points(&format!("{tag} pts"), &eqs.points, &ref_eqs.points);
                assert_eq_pos(&format!("{tag} pos_pts"), &eqs.pos_points, &ref_eqs.pos_points);
                for (i, ((_, g), (_, w))) in eqs.external.iter().zip(&ref_eqs.external).enumerate() {
                    eq_f32(g.row.impulse, w.row.impulse, &format!("{tag} ext {i} impulse"));
                    eq_f32(g.position_impulse, w.position_impulse, &format!("{tag} ext {i} pos_impulse"));
                }
            }
        }
    };

    // 1. Randomized finite + subnormal + signed-zero corpus covering len = 0..=4 and all modes.
    let mut rng = Rng(0x5017_E123_9876_5432);
    let mut bodies = Bodies::default();
    bodies.add(world, &[InstanceId { index: 1, generation: 1 }], Body { mass: 100.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, true);
    bodies.add(world, &[InstanceId { index: 2, generation: 1 }], Body { mass: 100.0, centre: Vec3::new(0.0, 5.0, 0.0), inertia: Mat3::IDENTITY }, true);
    bodies.velocity.linear[1] = Vec3::new(-0.0, 3.5, -1.25);
    for i in 2..34 {
        let inertia = Mat3::from_cols(
            Vec3::new(0.5 + (i % 5) as f32 * 0.4, rng.f32_signed(0.15), rng.f32_signed(0.1)),
            Vec3::new(rng.f32_signed(0.15), 0.7 + (i % 3) as f32 * 0.5, rng.f32_signed(0.1)),
            Vec3::new(rng.f32_signed(0.1), rng.f32_signed(0.1), 0.6 + (i % 4) as f32 * 0.3),
        );
        bodies.add(
            world,
            &[InstanceId { index: i as u32 + 1, generation: 1 }],
            Body { mass: 0.5 + (i % 7) as f32 * 1.3, centre: rng.vec3(6.0), inertia },
            false,
        );
        bodies.meta[i].prepared = true;
        if i % 7 == 0 {
            // Exercise small-body inverse inertia up to ~1e18 (main a1439d8f).
            bodies.inv_inertia[i] = Mat3::from_diagonal(Vec3::new(1e12, 1e15, 1e18));
        }
        if i % 5 == 0 {
            bodies.velocity.linear[i] = Vec3::new(specials[i % 8], specials[(i + 1) % 8], specials[(i + 2) % 8]);
            bodies.velocity.spin[i] = Vec3::new(specials[(i + 3) % 8], specials[(i + 4) % 8], specials[(i + 5) % 8]);
        } else {
            bodies.velocity.linear[i] = rng.vec3(15.0);
            bodies.velocity.spin[i] = rng.vec3(8.0);
        }
        bodies.correction.linear[i] = rng.vec3(0.05);
        bodies.correction.spin[i] = rng.vec3(0.05);
    }

    let dt = 1.0 / 240.0;
    let mut specs = Vec::new();
    for pair_idx in 0..160usize {
        let mode = pair_idx % 4;
        let (a, b) = match mode {
            0 => (0, 2 + (pair_idx % 32)),
            1 => (2 + (pair_idx % 32), 0),
            2 => (2 + (pair_idx % 31), 2 + ((pair_idx + 1) % 32)),
            _ => (1, 2 + (pair_idx % 32)),
        };
        let a = if a == b { 2 + ((b - 2 + 1) % 32) } else { a };
        let raw_n = rng.vec3(1.0);
        let normal = if raw_n.length_squared() > 1e-6 { raw_n.normalize() } else { Vec3::Y };
        let t1 = normal.any_orthonormal_vector();
        let t2 = normal.cross(t1);
        let friction = (pair_idx % 5) as f32 * 0.25;
        let elasticity = (pair_idx % 4) as f32 * 0.3;
        let rec = if pair_idx % 2 == 0 { RECOVERY } else { COARSE_RECOVERY };
        let pb = PairBuild::new(&bodies, [a, b], [normal, t1, t2], (friction, elasticity), rng.f32_signed(1.0), rec, (dt, pair_idx));
        let len = pair_idx % 5; // covers len = 0, 1, 2, 3, 4
        let mut m = Manifold { normal, len: len as u8, ..Default::default() };
        let mut warm_buf = [Impulse::default(); 4];
        for (k, (mp, wp)) in m.points[..len].iter_mut().zip(&mut warm_buf[..len]).enumerate() {
            let depth = match (pair_idx + k) % 5 {
                0 => -0.02,
                1 => -0.0,
                2 => 0.0,
                3 => f32::from_bits(0x0040_0000),
                _ => 0.05 + (k as f32 + 1.0) * 0.04,
            };
            *mp = super::super::collide::ContactPoint {
                pos: bodies.pos[b] + rng.vec3(1.5),
                depth,
                id: k as u32,
            };
            *wp = if pair_idx % 3 == 0 {
                Impulse::default()
            } else {
                Impulse {
                    feature: k as u32,
                    normal: if (pair_idx + k) % 4 == 0 { -0.0 } else { rng.f32_signed(4.0).max(0.0) },
                    tangent: rng.vec3(1.5),
                    ..Default::default()
                }
            };
        }
        specs.push((pb, m, warm_buf));
    }
    run_case("random_subnormal_contact_only", &bodies, &specs, false);
    run_case("random_subnormal_with_external", &bodies, &specs, true);

    // 2. Adversarial IEEE-754 edge cases: NaN, +/-Inf, -0.0, subnormals, overflow, and len == 0.
    let mut adv_bodies = Bodies::default();
    adv_bodies.add(world, &[InstanceId { index: 1, generation: 1 }], Body { mass: 100.0, centre: Vec3::ZERO, inertia: Mat3::IDENTITY }, true);
    for i in 1..=16usize {
        let s = specials[i - 1];
        let inertia = Mat3::from_diagonal(Vec3::new(1.0, 2.0, 3.0));
        adv_bodies.add(
            world,
            &[InstanceId { index: i as u32 + 1, generation: 1 }],
            Body { mass: 2.0, centre: Vec3::new(i as f32, 0.0, 0.0), inertia },
            false,
        );
        adv_bodies.meta[i].prepared = true;
        if i % 4 == 0 {
            adv_bodies.inv_inertia[i] = Mat3::from_diagonal(Vec3::new(s, 0.5, specials[(i + 5) % specials.len()]));
        }
        adv_bodies.velocity.linear[i] = Vec3::new(s, specials[(i + 3) % specials.len()], specials[(i + 7) % specials.len()]);
        adv_bodies.velocity.spin[i] = Vec3::new(specials[(i + 2) % specials.len()], s, specials[(i + 11) % specials.len()]);
        adv_bodies.correction.linear[i] = Vec3::new(s, -0.0, specials[(i + 1) % specials.len()]);
        adv_bodies.correction.spin[i] = Vec3::new(-0.0, s, specials[(i + 6) % specials.len()]);
    }
    let mut adv_specs = Vec::new();
    for (idx, &val) in specials.iter().enumerate() {
        let b = 1 + idx;
        let b2 = 1 + ((idx + 1) % 16);
        for &(pair_bodies, len) in &[([0, b], 0usize), ([0, b], 1), ([b, 0], 2), ([b, b2], 4)] {
            let normal = Vec3::new(0.6, 0.8, 0.0);
            let t1 = normal.any_orthonormal_vector();
            let t2 = normal.cross(t1);
            let friction = if idx % 3 == 0 { val } else { 0.5 };
            let pb = PairBuild::new(&adv_bodies, pair_bodies, [normal, t1, t2], (friction, 0.25), val, RECOVERY, (dt, adv_specs.len()));
            let mut m = Manifold { normal, len: len as u8, ..Default::default() };
            let mut warm_buf = [Impulse::default(); 4];
            for k in 0..len {
                let sv = specials[(idx + k) % specials.len()];
                m.points[k] = super::super::collide::ContactPoint {
                    pos: adv_bodies.pos[pair_bodies[1]] + Vec3::new(0.25 * k as f32, -0.5, 0.1),
                    depth: if k == 0 { sv } else { 0.12 },
                    id: k as u32,
                };
                warm_buf[k] = Impulse {
                    feature: k as u32,
                    normal: sv,
                    tangent: Vec3::new(sv, specials[(idx + k + 4) % specials.len()], -0.0),
                    ..Default::default()
                };
            }
            adv_specs.push((pb, m, warm_buf));
        }
    }
    run_case("adversarial_nan_inf_denormals", &adv_bodies, &adv_specs, false);
    run_case("adversarial_nan_inf_denormals_ext", &adv_bodies, &adv_specs, true);
}
