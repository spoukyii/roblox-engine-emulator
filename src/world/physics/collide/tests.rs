use super::*;
use glam::{Mat3, Vec3};

fn pose(pos: Vec3) -> Pose {
    Pose { pos, rot: Mat3::IDENTITY }
}
fn block(x: f32, y: f32, z: f32) -> Shape {
    Shape::Box { half: Vec3::new(x, y, z) }
}
fn cylinder(r: f32, half_len: f32) -> Shape {
    Shape::Cylinder { r, half_len }
}
fn near(a: f32, b: f32) {
    assert!((a - b).abs() < 2e-5, "{a} vs {b}");
}

#[test]
fn resting_boxes_keep_four_feature_ids_while_sliding() {
    let a = block(5.0, 1.0, 5.0);
    let b = block(1.0, 1.0, 1.0);
    let mut m = Manifold::default();
    let mut ids = [0; 4];
    for (i, x) in [0.0, 0.0001, 0.001, 0.01].into_iter().enumerate() {
        assert!(collide(&a, &pose(Vec3::ZERO), &b, &pose(Vec3::new(x, 1.98, 0.2)), 0.0, &mut m));
        assert_eq!(m.normal, Vec3::Y);
        assert_eq!(m.len, 4);
        for p in &m.points {
            near(p.depth, 0.02);
            near(p.pos.y, 0.99);
            near((p.pos.x - x).abs(), 1.0);
            near((p.pos.z - 0.2).abs(), 1.0);
        }
        let mut current = m.points.map(|p| p.id);
        current.sort();
        assert!(current.windows(2).all(|p| p[0] != p[1]));
        if i == 0 {
            ids = current;
        } else {
            assert_eq!(current, ids);
        }
    }
}

#[test]
fn nearly_parallel_box_edges_retain_both_contacts_in_either_order() {
    let tile = block(0.25, 2.0, 1.0);
    let a = Pose::IDENTITY;
    for (yaw, count) in [(0.0001, 2), (0.01, 1)] {
        let b = Pose { pos: Vec3::new(0.89, 0.0, -0.1), rot: Mat3::from_rotation_z(0.2) * Mat3::from_rotation_y(yaw) };
        for (first, second, normal) in [(a, b, Vec3::X), (b, a, Vec3::NEG_X)] {
            let mut m = Manifold::default();
            assert!(collide(&tile, &first, &tile, &second, 0.0, &mut m));
            assert_eq!(m.len, count);
            if count == 2 {
                assert_eq!(m.normal, normal);
                let [p, q, ..] = m.points;
                assert_ne!(p.id, q.id);
                assert!((p.pos.z - q.pos.z).abs() > 1.89);
            }
        }
    }
}

#[test]
fn embedded_boxes_follow_the_observed_exit_faces() {
    let mut m = Manifold::default();
    let slab = block(4.0, 12.0, 12.0);
    let b = block(1.0, 1.0, 1.0);
    for (dx, n) in [(0.0, Vec3::NEG_X), (0.1, Vec3::X), (-0.1, Vec3::NEG_X), (1.0, Vec3::X), (-1.0, Vec3::NEG_X)] {
        assert!(collide(&slab, &Pose::IDENTITY, &b, &pose(Vec3::X * dx), 0.0, &mut m));
        assert_eq!(m.normal, n);
        assert_eq!(m.len, 4);
        for p in &m.points {
            near(p.depth, 5.0 - dx.abs());
        }
    }
    let slab = block(8.0, 24.0, 8.0);
    let b = block(2.0, 2.0, 2.0);
    assert!(collide(&slab, &pose(Vec3::new(108.0, -24.0, 20.0)), &b, &pose(Vec3::new(108.0, -18.0, 20.0)), 0.0, &mut m));
    assert_eq!(m.normal, Vec3::NEG_Z);
    for p in &m.points {
        near(p.depth, 10.0);
    }
}

#[test]
fn tilted_face_and_crossed_edges() {
    let thin = block(2.0, 0.2, 0.2);
    let pa = pose(Vec3::ZERO);
    let b = Pose { pos: Vec3::Y * 0.39, rot: Mat3::from_rotation_y(0.7) };
    let mut m = Manifold::default();
    assert!(collide(&thin, &pa, &thin, &b, 0.0, &mut m));
    assert_eq!(m.len, 4);
    near(m.normal.y, 1.0);
    for p in &m.points {
        near(p.depth, 0.01);
    }
    let a = Pose { pos: Vec3::ZERO, rot: Mat3::from_rotation_x(0.4) };
    let ob = Mat3::from_rotation_y(0.7) * Mat3::from_rotation_x(-0.3);
    let n = a.rot.x_axis.cross(ob.x_axis).normalize();
    let off = |r: Mat3| r.y_axis * 0.2 * n.dot(r.y_axis).signum() + r.z_axis * 0.2 * n.dot(r.z_axis).signum();
    let b = Pose { pos: off(a.rot) + off(ob) - n * 0.01, rot: ob };
    assert!(collide(&thin, &a, &thin, &b, 0.0, &mut m));
    assert_eq!(m.len, 1);
    near(m.normal.dot(n), 1.0);
    near(m.points[0].depth, 0.01);
}

#[test]
fn rotated_box_clips_the_whole_incident_face() {
    let a = block(1.0, 1.0, 1.0);
    let b = Pose { pos: Vec3::new(0.1, 0.8, 0.2), rot: Mat3::from_rotation_y(0.37) * Mat3::from_rotation_z(0.18) };
    let mut m = Manifold::default();
    assert!(collide(&a, &Pose::IDENTITY, &a, &b, 0.02, &mut m));
    assert_eq!(m.len, 4);
    near(m.normal.y, 1.0);
    near(m.points.iter().map(|p| p.depth).fold(0.0, f32::max), 1.3628733);
}

#[test]
fn rotated_vertex_on_face_is_one_contact_at_first_touch() {
    let floor = block(4.0, 1.0, 4.0);
    let s = block(1.0, 1.0, 1.0);
    let rot = Mat3::from_rotation_z(0.4) * Mat3::from_rotation_x(0.3);
    let radius = (rot.transpose() * Vec3::Y).abs().element_sum();
    let b = Pose { pos: Vec3::Y * (1.0 + radius - 0.001), rot };
    let mut m = Manifold::default();
    assert!(collide(&floor, &pose(Vec3::ZERO), &s, &b, 0.0, &mut m));
    assert_eq!(m.len, 1);
    near(m.normal.y, 1.0);
    near(m.points[0].depth, 0.001);
}

#[test]
fn slopes_are_the_measured_wedge_and_corner_wedge_planes() {
    let h = Vec3::new(2.0, 3.0, 4.0);
    let ball = Shape::Ball { r: 0.5 };
    let cases = [
        (Shape::Wedge { half: h }, Vec3::ZERO, Vec3::new(0.0, 0.8, -0.6)),
        (Shape::CornerWedge { half: h }, Vec3::new(0.0, 0.0, -2.0), Vec3::new(-3.0, 2.0, 0.0).normalize()),
        (Shape::CornerWedge { half: h }, Vec3::new(1.0, 0.0, 0.0), Vec3::new(0.0, 0.8, 0.6)),
    ];
    for (s, q, n) in cases {
        let pa = pose(q + n * 0.49);
        let mut m = Manifold::default();
        assert!(collide(&ball, &pa, &s, &pose(Vec3::ZERO), 0.0, &mut m));
        near(m.normal.dot(-n), 1.0);
        near(m.points[0].depth, 0.01);
        assert!(m.points[0].pos.distance(q - n * 0.005) < 2e-5);
    }
}

#[test]
fn large_box_faces_preserve_incident_vertices_and_clip_at_the_boundary() {
    let floor = block(120.0, 0.25, 120.0);
    let box_shape = block(1.0, 1.0, 1.0);
    let mut placed = Pose { pos: Vec3::new(0.0, 1.2, 0.0), rot: Mat3::from_rotation_y(0.37) };
    let mut m = Manifold::default();
    assert!(collide(&floor, &Pose::IDENTITY, &box_shape, &placed, 0.0, &mut m));
    assert_eq!(m.len, 4);
    let mut ids = [16 | 1 | 4, 16 | 1 | 32, 16 | 8 | 4, 16 | 8 | 32].map(|v| super::contacts::feature_id(2, v));
    ids.sort_unstable();
    assert_eq!(m.points.map(|p| p.id), ids);
    for p in &m.points {
        near(p.pos.y, 0.225);
        near(p.depth, 0.05);
    }
    placed.pos.x = 119.8;
    assert!(collide(&floor, &Pose::IDENTITY, &box_shape, &placed, 0.0, &mut m));
    let points = &m.points[..usize::from(m.len)];
    assert!(points.len() >= 2 && points.iter().all(|p| p.pos.x <= 120.0));
    assert!(points.iter().any(|p| p.pos.x == 120.0));
}

#[test]
fn rotated_embedded_boxes_use_the_measured_face_in_both_orders() {
    let common = Mat3::from_rotation_x(0.29) * Mat3::from_rotation_y(0.47) * Mat3::from_rotation_z(-0.18);
    let relative = Mat3::from_rotation_y(0.37);
    let center = Vec3::new(280.0, 15.0, 350.0);
    for (outer, axis) in [(block(4.0, 12.0, 12.0), Vec3::NEG_X), (block(4.0, 12.0, 4.0), Vec3::NEG_Z), (block(4.0, 4.0, 4.0), Vec3::NEG_Y)] {
        for frame in [Mat3::IDENTITY, common] {
            for radius in [1.0, 0.025] {
                let inner = block(radius, radius, radius);
                let a = Pose { pos: center, rot: frame };
                let b = Pose { pos: center, rot: frame * relative };
                for (left, p, right, q) in [(&outer, &a, &inner, &b), (&inner, &b, &outer, &a)] {
                    let mut m = Manifold::default();
                    assert!(collide(left, p, right, q, 0.0, &mut m));
                    assert!(m.normal.dot(frame * axis) > 0.99999, "{left:?}, radius={radius}: {:?} vs {:?}", m.normal, frame * axis);
                }
            }
        }
    }
}

#[test]
fn packed_faces_borrow_the_authored_boundary_in_order() {
    let vertices = vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z];
    let faces = vec![vec![0, 2, 1], vec![0, 1, 3], vec![0, 3, 2], vec![1, 2, 3]];
    let hull = Hull::new(vertices, faces.clone()).unwrap();
    let packed = hull.faces();
    assert_eq!(packed.iter().len(), faces.len());
    for (i, face) in packed.iter().enumerate() {
        assert_eq!(face, faces[i]);
        assert_eq!(face, &packed[i]);
        if i > 0 {
            assert_eq!(packed[i - 1].as_ptr_range().end, face.as_ptr());
        }
    }
}

#[test]
fn decoded_cloud_shares_face_loops_at_two_scales() {
    let mut pts = vec![Vec3::ZERO, Vec3::Y, Vec3::Y];
    for x in [-1.0, 1.0] {
        for y in [-1.0, 1.0] {
            for z in [-1.0, 1.0] {
                pts.push(Vec3::new(x, y, z));
            }
        }
    }
    let h = Arc::new(Hull::from_points(&pts).unwrap());
    assert_eq!((h.vertices().len(), h.faces().len(), h.edges().len()), (8, 6, 12));
    let ball = Shape::Ball { r: 0.25 };
    let mut m = Manifold::default();
    for scale in [Vec3::new(0.1, 3.0, 0.5), Vec3::new(4.0, 0.6, 2.0)] {
        let s = Shape::Hull { hull: h.clone(), scale };
        assert!(collide(&s, &pose(Vec3::ZERO), &ball, &pose(Vec3::Y * (scale.y + 0.24)), 0.0, &mut m));
        near(m.normal.y, 1.0);
        near(m.points[0].depth, 0.01);
    }
    let wedge = Hull::from_points(&[Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z]).unwrap();
    let slope = Shape::Hull { hull: Arc::new(wedge), scale: Vec3::new(1.0, 2.0, 4.0) };
    let n = Vec3::new(1.0, 0.5, 0.25).normalize();
    let q = Vec3::new(1.0, 2.0, 4.0) / 3.0;
    assert!(collide(&slope, &pose(Vec3::ZERO), &ball, &pose(q + 0.24 * n), 0.0, &mut m));
    near(m.normal.dot(n), 1.0);
    near(m.points[0].depth, 0.01);
}

#[test]
fn triangulation_diagonals_do_not_split_a_resting_patch() {
    let v: Vec<_> =
        (0..8).map(|i| Vec3::new(if i & 1 == 0 { -1.0 } else { 1.0 }, if i & 2 == 0 { -1.0 } else { 1.0 }, if i & 4 == 0 { -1.0 } else { 1.0 })).collect();
    let mut triangles = Vec::new();
    for [a, b, c, d] in [[0, 1, 3, 2], [4, 5, 7, 6], [0, 1, 5, 4], [2, 3, 7, 6], [0, 2, 6, 4], [1, 3, 7, 5]] {
        triangles.push(vec![a, b, c]);
        triangles.push(vec![a, c, d]);
    }
    let h = Arc::new(Hull::new(v, triangles).unwrap());
    assert_eq!((h.faces().len(), h.edges().len()), (6, 12));
    let floor = Shape::Hull { hull: h, scale: Vec3::new(4.0, 1.0, 4.0) };
    let mut m = Manifold::default();
    assert!(collide(&floor, &Pose::IDENTITY, &block(1.0, 1.0, 1.0), &pose(Vec3::Y * 1.98), 0.0, &mut m));
    assert_eq!(m.len, 4);
    for p in &m.points {
        near(p.pos.x.abs(), 1.0);
        near(p.pos.z.abs(), 1.0);
        near(p.depth, 0.02);
    }
}

#[test]
fn flat_hull_has_two_sides_and_a_finite_boundary() {
    let pts = [Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 0.0, -1.0), Vec3::new(1.0, 0.0, 1.0), Vec3::new(-1.0, 0.0, 1.0), Vec3::ZERO];
    let h = Arc::new(Hull::from_points(&pts).unwrap());
    assert_eq!((h.faces().len(), h.edges().len()), (2, 4));
    let sheet = Shape::Hull { hull: h, scale: Vec3::ONE };
    let b = Shape::Ball { r: 0.2 };
    let mut m = Manifold::default();
    for sign in [-1.0, 1.0] {
        assert!(collide(&sheet, &pose(Vec3::ZERO), &b, &pose(Vec3::Y * sign * 0.19), 0.0, &mut m));
        near(m.normal.y, sign);
        near(m.points[0].depth, 0.01);
    }
    assert!(!collide(&sheet, &pose(Vec3::ZERO), &b, &pose(Vec3::X * 1.3), 0.0, &mut m));
    assert!(!collide(&sheet, &pose(Vec3::ZERO), &sheet, &pose(Vec3::X * 3.0), 0.01, &mut m));
    assert!(collide(&sheet, &pose(Vec3::ZERO), &sheet, &pose(Vec3::X * 2.03), 0.04, &mut m));
    near(m.points[0].depth, -0.03);
    near(m.normal.x, 1.0);
    assert!(Hull::from_points(&[Vec3::ZERO, Vec3::X, Vec3::X * 2.0]).is_none());
}

#[test]
fn signed_margin_at_corners_and_caps() {
    let s = block(1.0, 1.0, 1.0);
    let mut m = Manifold::default();
    let p = pose(Vec3::ZERO);
    for b in [s.clone(), cylinder(1.0, 1.0)] {
        let pos = Vec3::new(2.03, 2.04, 0.0);
        assert!(!collide(&s, &p, &b, &pose(pos), 0.049, &mut m));
        assert_eq!(m.len, 0);
        assert!(collide(&s, &p, &b, &pose(pos), 0.051, &mut m));
        near(m.points[0].depth, -0.05);
    }
    let ball = Shape::Ball { r: 0.2 };
    let cyl = cylinder(1.0, 0.5);
    assert!(collide(&ball, &pose(Vec3::new(0.56, 1.08, 0.0)), &cyl, &p, 0.0, &mut m));
    near(m.points[0].depth, 0.1);
}

#[test]
fn small_box_inside_a_long_cylinder_uses_its_transverse_projection() {
    let a = block(0.039231043, 0.14727688, 0.051687684);
    let b = cylinder(29.398853, 702.2907);
    let pa = Pose {
        pos: Vec3::ZERO,
        rot: Mat3::from_cols(
            Vec3::new(0.6462322, 0.7475044, -0.15369144),
            Vec3::new(-0.7266792, 0.5412408, -0.4230789),
            Vec3::new(-0.23306927, 0.3850916, 0.8929632),
        ),
    };
    let pb = Pose {
        pos: Vec3::ZERO,
        rot: Mat3::from_cols(
            Vec3::new(-0.28512427, 0.89662606, -0.3387712),
            Vec3::new(0.9159855, 0.358979, 0.17917764),
            Vec3::new(0.28226706, -0.2592216, -0.9236501),
        ),
    };
    let mut m = Manifold::default();
    assert!(collide(&a, &pa, &b, &pb, 0.0, &mut m));
    assert!(m.normal.dot(pb.rot.x_axis).abs() < 2e-6);
    let expected = (pa.rot.transpose() * m.normal).abs().dot(Vec3::new(0.039231043, 0.14727688, 0.051687684)) + 29.398853;
    near(m.points[0].depth, expected);
}

#[test]
fn wide_disk_against_a_thin_hull_edge_reaches_its_support_plane() {
    let a = cylinder(29.003744, 0.4301944);
    let pa = Pose {
        pos: Vec3::ZERO,
        rot: Mat3::from_cols(
            Vec3::new(-0.06442053, 0.9212044, -0.3837088),
            Vec3::new(0.14163949, -0.3721742, -0.917292),
            Vec3::new(-0.98781997, -0.11344075, -0.10650326),
        ),
    };
    let pb = Pose {
        pos: Vec3::ZERO,
        rot: Mat3::from_cols(
            Vec3::new(-0.5338199, 0.15252654, 0.8317283),
            Vec3::new(-0.81783456, -0.34310094, -0.46198308),
            Vec3::new(0.21490207, -0.9268319, 0.3078956),
        ),
    };
    let mut vertices = Vec::new();
    for i in 0..6 {
        let (s, c) = (std::f64::consts::TAU * i as f64 / 6.0).sin_cos();
        vertices.push(Vec3::new(c as f32, -1.0, s as f32));
        vertices.push(Vec3::new(0.21 + 0.72 * c as f32, 0.83, 0.72 * s as f32));
    }
    let scale = Vec3::new(0.044127423, 0.06327151, 120.09618);
    let hull = Shape::Hull { hull: Arc::new(Hull::from_points(&vertices).unwrap()), scale };
    let mut m = Manifold::default();
    assert!(collide(&a, &pa, &hull, &pb, 0.0, &mut m));
    let local = pa.rot.transpose() * m.normal;
    let support_a = 0.4301944 * local.x.abs() + 29.003744 * local.y.hypot(local.z);
    let support_b = vertices.iter().map(|v| m.normal.dot(pb.rot * (*v * scale))).fold(f32::INFINITY, f32::min);
    assert!((m.points[0].depth - support_a + support_b).abs() < 0.00015);
    assert!((28.709..28.726).contains(&m.points[0].depth));
}

#[test]
fn nearly_axial_wedge_edges_keep_the_cylinder_cap_contact() {
    let a = cylinder(0.32230493, 2.014821);
    let b = Shape::Wedge { half: Vec3::new(0.04099222, 0.7261134, 0.80469686) };
    let axis = Vec3::new(-0.43479022, -0.5250434, -0.731633);
    let pa = Pose {
        pos: Vec3::new(-1.3970587, 0.29277694, 1.0341835),
        rot: Mat3::from_cols(axis, Vec3::new(-0.682258, 0.72233784, -0.11292494), Vec3::new(0.5877767, 0.45006385, -0.6722805)),
    };
    let pb = Pose {
        pos: Vec3::new(-0.44254485, 1.975839, 1.9119384),
        rot: Mat3::from_cols(axis, Vec3::new(0.7090225, 0.30130148, -0.63757706), Vec3::new(0.5551978, -0.79595655, 0.24126469)),
    };
    let mut m = Manifold::default();
    assert!(collide(&a, &pa, &b, &pb, 0.0, &mut m));
    near(m.points[0].depth, 0.11492481);
    near(m.normal.dot(-axis), 1.0);
}

#[test]
fn skew_cylinders_keep_the_rim_witness_on_the_long_side() {
    // A very long generator and a small rim form nearly collinear EPA triangles.
    let thin = cylinder(0.12000872, 432.7503);
    let thick = cylinder(1.0719247, 8.46528);
    let pa = Pose {
        pos: Vec3::new(-264.66696, -305.3853, 43.655296),
        rot: Mat3::from_cols(
            Vec3::new(-0.7957195, 0.4091017, 0.44661644),
            Vec3::new(0.60424685, 0.58665377, 0.53918743),
            Vec3::new(-0.0414267, 0.69890857, -0.71401024),
        ),
    };
    let pb = Pose {
        pos: Vec3::new(78.532974, -479.8561, -153.22327),
        rot: Mat3::from_cols(
            Vec3::new(-0.1737937, 0.683677, -0.70878875),
            Vec3::new(0.19713119, -0.6810215, -0.70522976),
            Vec3::new(-0.96484977, -0.26228887, -0.016416805),
        ),
    };
    let mut m = Manifold::default();
    assert!(collide(&thick, &pb, &thin, &pa, 0.0, &mut m));
    assert!((m.points[0].depth - 0.43891346).abs() < 0.0001);
    let n = Vec3::new(0.46190992, 0.6922492, 0.554_464);
    assert!(m.normal.dot(n) > 0.99999);
}

#[test]
fn substep_contact_side_changes_with_wall_thickness_and_phase() {
    // Studio 0.747: one-stud balls at 1920 and 3840 studs/s can cross four-stud walls on a 1/240 s tick.
    let ball = Shape::Ball { r: 0.5 };
    let wall = block(2.0, 10.0, 10.0);
    let mut m = Manifold::default();
    for (x, normal) in [(-1.75, Vec3::X), (1.75, Vec3::NEG_X)] {
        assert!(collide(&ball, &pose(Vec3::X * x), &wall, &Pose::IDENTITY, 0.0, &mut m));
        assert_eq!(m.normal, normal);
    }
    assert!(!collide(&ball, &pose(Vec3::X * (-4.5)), &wall, &Pose::IDENTITY, 0.0, &mut m));
    assert!(!collide(&ball, &pose(Vec3::X * (-4.5 + 1920.0 / 240.0)), &wall, &Pose::IDENTITY, 0.0, &mut m));
}

#[test]
fn thin_box_hits_depend_on_the_substep_and_launch_phase() {
    // At 30 studs/s the 0.747 client stops the last two launches; at 120 it stops only the last.
    let projectile = block(0.025, 0.2, 0.5);
    let wall = block(0.05, 0.4, 2.0);
    for (speed, hz, stopped) in
        [(30.0, 120.0, [false, false, true, true]), (120.0, 240.0, [false, false, false, true]), (480.0, 240.0, [false; 4]), (1920.0, 240.0, [false; 4])]
    {
        for (i, gap) in [0.015, 0.075, 0.21, 0.47].into_iter().enumerate() {
            let mut x = -0.075 - gap;
            let mut m = Manifold::default();
            let impact = loop {
                x += speed / hz;
                if x > 0.075 {
                    break false;
                }
                if collide(&projectile, &pose(Vec3::X * x), &wall, &Pose::IDENTITY, 0.0, &mut m) {
                    break m.normal.x > 0.0;
                }
            };
            assert_eq!(impact, stopped[i], "speed {speed}, gap {gap}");
        }
    }
}

#[test]
fn cylinder_side_cap_and_lens_manifolds() {
    let cyl = cylinder(1.0, 2.0);
    let floor = block(5.0, 1.0, 5.0);
    let p = pose(Vec3::ZERO);
    let mut m = Manifold::default();
    assert!(collide(&floor, &p, &cyl, &pose(Vec3::Y * 1.99), 0.0, &mut m));
    assert_eq!(m.len, 2);
    near(m.points[0].pos.x.abs(), 2.0);
    near(m.points[1].pos.x.abs(), 2.0);
    let wall = block(1.0, 5.0, 5.0);
    assert!(collide(&wall, &p, &cyl, &pose(Vec3::X * 2.99), 0.0, &mut m));
    assert_eq!(m.len, 4);
    for q in &m.points {
        near(q.depth, 0.01);
        near(q.pos.y.hypot(q.pos.z), 1.0);
    }
    assert!(collide(&cyl, &p, &cyl, &pose(Vec3::new(3.99, 1.95, 0.0)), 0.0, &mut m));
    assert_eq!(m.len, 4);
    for q in &m.points {
        near(q.depth, 0.01);
        assert!(q.pos.y >= 0.95 - 1e-5 && q.pos.y <= 1.0 + 1e-5);
    }
}

#[test]
fn cylinder_and_box_use_the_endpoint_of_each_contact_interval() {
    let a = cylinder(1.0, 1.0);
    let b = block(2.0, 1.0, 1.0);
    let rotation = Mat3::from_rotation_x(0.71);
    let mut m = Manifold::default();
    let mut pa = Pose { pos: Vec3::new(0.5, 1.6, 1.8), rot: rotation };
    assert!(collide(&a, &pa, &b, &Pose::IDENTITY, 1e-5, &mut m));
    assert_eq!(m.len, 2);
    assert_ne!(m.points[0].id, m.points[1].id);
    near(m.normal.dot(Vec3::new(0.0, -0.6, -0.8)), 1.0);
    near(m.points[0].pos.x, -0.5);
    near(m.points[1].pos.x, 1.5);
    pa.pos = Vec3::new(3.03, 1.624, 1.832);
    assert!(!collide(&a, &pa, &b, &Pose::IDENTITY, 0.049, &mut m));
    assert!(collide(&a, &pa, &b, &Pose::IDENTITY, 0.051, &mut m));
    assert_eq!(m.len, 1);
    near(m.points[0].depth, -0.05);
    near(m.normal.dot(Vec3::new(-0.6, -0.48, -0.64)), 1.0);
}

#[test]
fn convex_hull_validation_and_displaced_local_vertices() {
    let offset = Vec3::new(4.0, 3.0, 2.0);
    let verts = vec![offset, offset + Vec3::X * 2.0, offset + Vec3::Y * 2.0, offset + Vec3::Z * 2.0];
    let faces = vec![vec![0, 1, 2], vec![0, 1, 3], vec![0, 2, 3], vec![1, 2, 3]];
    assert!(Hull::new(verts.clone(), faces[..3].to_vec()).is_none());
    let h = Shape::Hull { hull: Arc::new(Hull::new(verts, faces).unwrap()), scale: Vec3::ONE };
    let b = Shape::Ball { r: 0.5 };
    let n = Vec3::ONE.normalize();
    let q = offset + Vec3::splat(2.0 / 3.0);
    let mut m = Manifold::default();
    assert!(collide(&h, &pose(Vec3::ZERO), &b, &pose(q + 0.48 * n), 0.0, &mut m));
    near(m.points[0].depth, 0.02);
    near(m.normal.dot(n), 1.0);
}

#[test]
fn tilted_cylinders_keep_surface_contacts_in_both_orders() {
    let floor = block(8.0, 0.5, 8.0);
    let rod = cylinder(1.0, 2.0);
    for angle in [0.0, 1e-7, 1e-5, 0.001, 0.005] {
        for upright in [false, true] {
            let rot = Mat3::from_rotation_z(angle + if upright { std::f32::consts::FRAC_PI_2 } else { 0.0 });
            let body = Pose { pos: Vec3::Y * (0.47 + if upright { 2.0 } else { 1.0 }), rot };
            for reverse in [false, true] {
                let mut m = Manifold::default();
                let hit = if reverse {
                    collide(&rod, &body, &floor, &Pose::IDENTITY, 0.0, &mut m)
                } else {
                    collide(&floor, &Pose::IDENTITY, &rod, &body, 0.0, &mut m)
                };
                assert!(hit);
                assert_eq!(m.len, if upright { 4 } else { 2 }, "angle={angle} upright={upright} reverse={reverse}");
                let n = if reverse { -m.normal } else { m.normal };
                let mut lo = Vec3::splat(f32::INFINITY);
                let mut hi = Vec3::splat(f32::NEG_INFINITY);
                for pt in &m.points[..usize::from(m.len)] {
                    near((pt.pos + n * (pt.depth * 0.5)).y, 0.5);
                    let local = rot.transpose() * (pt.pos - n * (pt.depth * 0.5) - body.pos);
                    if upright {
                        near(local.x.abs(), 2.0);
                    } else {
                        near(local.y.hypot(local.z), 1.0);
                    }
                    lo = lo.min(local);
                    hi = hi.max(local);
                }
                if upright {
                    assert!((hi.y - lo.y).min(hi.z - lo.z) > 1.3);
                } else {
                    assert!(hi.x - lo.x > 3.9);
                }
            }
        }
        let other = Pose { pos: Vec3::X * 3.97, rot: Mat3::from_rotation_z(angle) };
        let mut m = Manifold::default();
        assert!(collide(&rod, &Pose::IDENTITY, &rod, &other, 0.0, &mut m));
        assert_eq!(m.len, 4, "cap-on-cap angle={angle} {m:?}");
    }
}

#[test]
fn flush_box_ids_survive_translation_rotation_and_clipped_octagons() {
    fn ids(a: &Shape, b: &Shape, p: Pose) -> [u32; 4] {
        let mut m = Manifold::default();
        assert!(collide(a, &Pose::IDENTITY, b, &p, 0.0, &mut m));
        assert_eq!(m.len, 4, "{p:?}");
        let mut ids = m.points.map(|p| p.id);
        ids.sort_unstable();
        assert!(ids.windows(2).all(|p| p[0] != p[1]));
        ids
    }
    let lower = block(2.0, 0.6, 1.0);
    for (width, yaw) in [(1.0, 0.0), (0.7, 0.0), (1.0, std::f32::consts::FRAC_PI_4)] {
        let upper = block(2.0, 0.6, width);
        let center = Vec3::Y * 1.19;
        let turn = Mat3::from_rotation_y(yaw);
        let base = ids(&lower, &upper, Pose { pos: center, rot: turn });
        for i in 0..2000 {
            let t = i as f32 * 0.718;
            let (s, c) = t.sin_cos();
            let p = Pose {
                pos: center + Vec3::new(s, 0.0, c) * 1e-6,
                rot: turn * Mat3::from_rotation_x(c * 1e-7) * Mat3::from_rotation_z(s * 1e-7),
            };
            assert_eq!(ids(&lower, &upper, p), base, "width={width} yaw={yaw} frame={i}");
        }
    }
}

#[test]
fn a_tilted_stack_keeps_the_features_that_intersected() {
    // Tower-twelve, layers 2 and 3 at fine tick 13, in the lower box's frame.
    let layer = block(2.5, 0.625, 2.5);
    let upper = Pose {
        pos: Vec3::new(-0.0003044234, 1.2396504, 0.0010994141),
        rot: Mat3::from_cols(
            Vec3::new(0.9999998, 0.00054089003, -0.000050753384),
            Vec3::new(-0.00054081035, 0.99999857, 0.0015575292),
            Vec3::new(0.000051595795, -0.0015575013, 0.99999875),
        ),
    };
    let mut m = Manifold::default();
    assert!(collide(&layer, &Pose::IDENTITY, &layer, &upper, 0.0, &mut m));
    assert_eq!(m.len, 4);
    let features = [(6, 24), (3, 20), (2, 49), (10, 48)];
    assert_eq!(m.points.map(|p| p.id), features.map(|(a, b)| super::contacts::feature_id(a, b)));
}

#[test]
fn turned_flat_bricks_keep_four_points_through_tilt_and_margin() {
    let brick = block(2.0, 0.6, 1.0);
    for angle in [std::f32::consts::FRAC_PI_6, std::f32::consts::FRAC_PI_4] {
        for i in 0..2000 {
            let (s, c) = (i as f32 * 0.613).sin_cos();
            let p = Pose {
                pos: Vec3::Y * 1.19,
                rot: Mat3::from_rotation_y(angle) * Mat3::from_rotation_x(s * 1e-5) * Mat3::from_rotation_z(c * 1e-5),
            };
            let mut m = Manifold::default();
            assert!(collide(&brick, &Pose::IDENTITY, &brick, &p, 0.0, &mut m));
            assert_eq!(m.len, 4, "angle={angle} frame={i}");
            assert!(m.normal.y > 0.99999);
        }
    }
    let p = Pose { pos: Vec3::Y * 1.22, rot: Mat3::from_rotation_z(0.001) };
    let floor = block(8.0, 0.6, 8.0);
    let mut m = Manifold::default();
    assert!(collide(&floor, &Pose::IDENTITY, &brick, &p, 0.05, &mut m));
    assert_eq!(m.len, 4);
    assert!(m.points.iter().all(|q| q.depth < 0.0 && q.depth >= -0.05));
}

#[test]
fn nearly_flat_boxes_keep_the_winning_edge_at_an_unsupported_corner() {
    // At the first changed pair in pile-100, the two outer corners overlap without either face supporting the opposite center.
    let cube = block(1.0, 1.0, 1.0);
    let lower = Pose { pos: Vec3::ZERO, rot: Mat3::from_rotation_x(3e-6) * Mat3::from_rotation_z(-3e-6) };
    for (offset, count) in [(Vec3::new(-1.68, 1.95, 1.68), 1), (Vec3::Y * 1.95, 4)] {
        let upper = Pose { pos: offset, rot: Mat3::from_rotation_y(-1f32.to_radians()) };
        for (a, b, sign) in [(&lower, &upper, 1.0), (&upper, &lower, -1.0)] {
            let mut out = Manifold::default();
            assert!(collide(&cube, a, &cube, b, 0.0, &mut out));
            assert_eq!(out.len, count);
            assert!(out.normal.y * sign > 0.99999);
            for p in &out.points[..usize::from(out.len)] { near(p.depth, 0.05); }
        }
    }
}

#[test]
fn the_full_width_of_a_straight_ledge_supports_an_overhanging_box() {
    // Surface-motion-sorter, fine tick 310, just past the end of the belt.
    let ledge = block(8.0, 0.3, 2.5);
    let load = block(0.8, 0.8, 0.8);
    let pose = Pose {
        pos: Vec3::new(8.181358, 1.0944772, 0.000021),
        rot: Mat3::from_rotation_z(-0.00079183) * Mat3::from_rotation_x(0.0000438),
    };
    for (a, pa, b, pb) in [(&ledge, Pose::IDENTITY, &load, pose), (&load, pose, &ledge, Pose::IDENTITY)] {
        let mut m = Manifold::default();
        assert!(collide(a, &pa, b, &pb, 0.0, &mut m));
        assert_eq!(m.len, 4);
    }
}

#[test]
fn sheets_edge_on_floor_wedge_and_other_sheet_have_finite_witnesses() {
    let hull = Arc::new(
        Hull::from_points(&[Vec3::new(-1., 0., -1.), Vec3::new(1., 0., -1.), Vec3::new(1., 0., 1.), Vec3::new(-1., 0., 1.)]).unwrap(),
    );
    let sheet = Shape::Hull { hull, scale: Vec3::ONE };
    let floor = block(3., 0.5, 3.);
    let wedge = Shape::Wedge { half: Vec3::splat(1.) };
    let edge = Mat3::from_cols(Vec3::X, Vec3::Z, Vec3::NEG_Y);
    for (other, y, expected) in [(&floor, 1.49, 2u8), (&wedge, 0.8, 1), (&sheet, 0.0, 1)] {
        let p = Pose { pos: Vec3::Y * y, rot: edge };
        for reverse in [false, true] {
            let mut m = Manifold::default();
            let hit = if reverse {
                collide(&sheet, &p, other, &Pose::IDENTITY, 0., &mut m)
            } else {
                collide(other, &Pose::IDENTITY, &sheet, &p, 0., &mut m)
            };
            assert!(hit && m.len >= expected);
            for pt in &m.points[..usize::from(m.len)] {
                assert!(pt.pos.is_finite() && pt.depth.is_finite());
            }
            if std::ptr::eq(other, &floor) {
                assert_eq!(m.len, 2);
                near(m.points[0].depth, 0.01);
            }
        }
    }
}

#[test]
fn invalid_poses_and_shape_dimensions_clear_prior_contacts_in_both_orders() {
    let box_ = block(1., 1., 1.);
    let hull = Arc::new(Hull::from_points(&[Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z]).unwrap());
    let good = [
        box_.clone(), Shape::Ball { r: 1.0 }, cylinder(1.0, 1.0), Shape::Wedge { half: Vec3::ONE },
        Shape::CornerWedge { half: Vec3::ONE }, Shape::Hull { hull: hull.clone(), scale: Vec3::ONE },
    ];
    let test = |s: &Shape, p: Pose| {
        for other in &good {
            for reverse in [false, true] {
                let mut m = Manifold { len: 4, ..Manifold::default() };
                let hit = if reverse { collide(s, &p, other, &Pose::IDENTITY, 0.0, &mut m) }
                    else { collide(other, &Pose::IDENTITY, s, &p, 0.0, &mut m) };
                assert!(!hit && m.len == 0);
            }
        }
    };
    for bad in [0., -1., f32::INFINITY, f32::NAN] {
        let h = Vec3::new(1., bad, 1.);
        for s in [
            Shape::Ball { r: bad },
            Shape::Cylinder { r: 1., half_len: bad },
            Shape::Box { half: h },
            Shape::Wedge { half: h },
            Shape::CornerWedge { half: h },
            Shape::Hull { hull: hull.clone(), scale: h },
        ] {
            test(&s, Pose::IDENTITY);
        }
    }
    for p in [
        pose(Vec3::splat(f32::NAN)),
        pose(Vec3::splat(f32::INFINITY)),
        Pose { pos: Vec3::ZERO, rot: Mat3::ZERO },
        Pose { pos: Vec3::ZERO, rot: Mat3::from_cols(Vec3::X, Vec3::Y, Vec3::splat(f32::NAN)) },
    ] {
        for shape in &good { test(shape, p); }
    }
}

#[path = "verification.rs"]
mod verification;

#[test]
fn quantized_cloud_keeps_both_intersecting_coplanar_faces() {
    // Removing any one input made the former constructor succeed or the cloud lose volume.
    let points = [
        Vec3::new(0.75, 0.75, 1.5),
        Vec3::new(0.5, 1.0, 1.5),
        Vec3::new(-1.0, 1.0, 0.0),
        Vec3::new(-1.0, -0.75, -1.75),
        Vec3::new(-0.5, -0.5, 0.5),
        Vec3::new(0.0, 1.0, 1.0),
        Vec3::new(-0.25, -0.75, 0.75),
    ];
    let hull = Hull::from_points(&points).expect("a full-dimensional quarter-stud grid cloud");
    assert_eq!(hull.faces().len(), 6);
    for (face, n) in hull.faces().iter().zip(hull.normals()) {
        let a = hull.vertices()[face[0] as usize].as_dvec3();
        assert!(points.iter().all(|p| n.dot(p.as_dvec3() - a) <= 1e-9));
    }
}

#[test]
fn nearly_parallel_curved_support_requires_a_separating_plane_to_reject_the_margin() {
    let a = cylinder(5.0, 1.0);
    let b = cylinder(1.0, 1.0);
    for angle in [1e-7_f32, 1e-5, 0.001, 0.005] {
        let rot = Mat3::from_rotation_z(angle);
        let radius = angle.cos() + angle.sin();
        for gap in [0.0001_f32, 0.02] {
            let other = Pose { pos: Vec3::new(1.0 + radius + gap, 0.1, 0.0), rot };
            let (fa, fb) = (super::poly::Frame::new(&a, &Pose::IDENTITY), super::poly::Frame::new(&b, &other));
            let left = super::poly::Placed::new(&a, &fa, &Pose::IDENTITY, Vec3::ZERO);
            let right = super::poly::Placed::new(&b, &fb, &other, Vec3::ZERO);
            let mut separated = false;
            assert!(super::support::query(left, right, f64::from(gap)*0.5, &mut separated).is_none());
            assert!(separated, "angle={angle} gap={gap}");
            separated = false;
            let witness = super::support::query(left, right, f64::from(gap)*1.5, &mut separated).unwrap();
            assert!(!separated);
            assert!((witness.depth + f64::from(gap)).abs() < 5e-7 && witness.n.x > 0.99999);
        }
    }
}

#[test]
fn centered_primitives_follow_all_server_containment_lanes() {
    let quarter = Mat3::from_cols(Vec3::NEG_Z, Vec3::Y, Vec3::X);
    let half_turn = Mat3::from_cols(Vec3::NEG_X, Vec3::Y, Vec3::NEG_Z);
    let yaws = [Mat3::IDENTITY, quarter, half_turn, Mat3::from_rotation_y(1e-6), Mat3::from_rotation_y(-1e-6)];
    let mut count = 0;
    for (slab_half, inner_half, offset, wide) in [
        (Vec3::new(8.0, 24.0, 8.0), 2.0, 6.0, true),
        (Vec3::new(8.0, 24.0, 8.0), 2.0, 0.0, true),
        (Vec3::new(4.0, 12.0, 12.0), 1.0, 0.0, false),
    ] {
        let slab = Shape::Box { half: slab_half };
        let half = Vec3::splat(inner_half);
        let mut check = |shape: &Shape, rotation: Mat3, before: bool, expected: Vec3| {
            let inner = Pose { pos: Vec3::Y * offset, rot: rotation };
            let mut out = Manifold::default();
            let hit = if before {
                collide(shape, &inner, &slab, &Pose::IDENTITY, 0.0, &mut out)
            } else {
                collide(&slab, &Pose::IDENTITY, shape, &inner, 0.0, &mut out)
            };
            let exit = if before { -out.normal } else { out.normal };
            assert!(hit && out.len > 0 && exit.dot(expected) > 0.99999, "{shape:?} before={before} yaw={rotation:?} got {exit:?}, want {expected:?}");
            assert!(out.points[..usize::from(out.len)].iter().all(|p| p.pos.is_finite() && p.depth > 0.0));
            count += 1;
        };
        let slab_exit = if wide { Vec3::NEG_Z } else { Vec3::NEG_X };
        for (i, rot) in yaws.into_iter().enumerate() {
            let cube_exit = if wide { [Vec3::Z, Vec3::X, Vec3::NEG_Z, Vec3::Z, Vec3::Z][i] }
                else { [Vec3::X, Vec3::X, Vec3::NEG_X, Vec3::X, Vec3::X][i] };
            check(&Shape::Box { half }, rot, false, slab_exit);
            check(&Shape::Box { half }, rot, true, cube_exit);
        }
        if offset == 0.0 {
            for (shape, exit) in [
                (Shape::Ball { r: inner_half }, Vec3::X),
                (cylinder(inner_half, inner_half), if wide { Vec3::NEG_Z } else { Vec3::X }),
                (Shape::Wedge { half }, slab_exit),
                (Shape::CornerWedge { half }, slab_exit),
            ] {
                check(&shape, Mat3::IDENTITY, false, exit);
                check(&shape, Mat3::IDENTITY, true, exit);
            }
        }
    }
    assert_eq!(count, 46);
}
