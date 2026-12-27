//! CFrame arithmetic for the 3D world (single precision, as Roblox's CFrame): conversions between
//! the engine's stored `dom::CFrame` and glam transforms, the Euler angle forms Roblox reads
//! (Orientation: `CFrame:ToOrientation()`, YXZ; Rotation: `CFrame:ToEulerAnglesXYZ()`, XYZ), and
//! the values scripts see.


use glam::{Affine3A, Mat3, Vec3, Vec3A};
use rbx_dom_weak::types as dom;

use crate::value::Value;

#[doc(hidden)]
pub use r_engine_base::world::frame::in_base;
#[doc(hidden)]
pub use r_engine_project::world::frame::in_project;
#[doc(hidden)]
pub use r_engine_kinds::world::frame::in_kinds;
#[doc(hidden)]
pub use r_engine_physics::world::frame::in_physics;
pub use in_base::from_affine;
pub use in_project::{orthonormalized_within, stored_rotation};
pub use in_kinds::{affine_of, cframe_value, to_affine, vector_of};
pub use in_physics::{stored_transform, translation};

/// A simulated part's rotation after one more physics step that doesn't turn it: R (3 − RᵀR) / 2, which takes out what R is off from
/// a rotation, worked out in double and kept in float32. The entries near 1 move by a float step at most and the small ones settle over
/// a few steps (98 rotations of free parts in zero gravity, each reproduced to the last bit at every reading: Studio 0.751,
/// tools/parity/probes/studio_free_rotation_steps.luau).
pub fn settled(rotation: &dom::Matrix3) -> dom::Matrix3 {
    let r = [rotation.x, rotation.y, rotation.z].map(|row| [f64::from(row.x), f64::from(row.y), f64::from(row.z)]);
    let off = |i: usize, j: usize| (if i == j { 3.0 } else { 0.0 }) - (0..3).map(|k| r[k][i] * r[k][j]).sum::<f64>();
    let row = |i: usize| {
        let entry = |j: usize| ((0..3).map(|k| r[i][k] * off(k, j)).sum::<f64>() * 0.5) as f32;
        dom::Vector3::new(entry(0), entry(1), entry(2))
    };
    dom::Matrix3::new(row(0), row(1), row(2))
}

pub fn vector_value(vector: Vec3) -> Value {
    Value::Vector3(dom::Vector3::new(vector.x, vector.y, vector.z))
}

/// A rotation's rows (glam is column-major)
fn rows_of(matrix: &Mat3) -> [[f32; 3]; 3] {
    let r = |row: usize, col: usize| matrix.col(col)[row];
    [[r(0, 0), r(0, 1), r(0, 2)], [r(1, 0), r(1, 1), r(1, 2)], [r(2, 0), r(2, 1), r(2, 2)]]
}

/// `CFrame:ToOrientation()` in degrees (Ry * Rx * Rz): the datatype's own decomposition (lune_roblox's float32::to_euler,
/// G3D's branches, locked when the middle term is within seven float steps of 1 or -1), each angle turned to degrees. A
/// client's Attachment.Orientation and its world forms read it so; a part's are [`part_degrees`] of it (measured on a 0.747
/// playing client and a server, two sessions: tools/parity/probes/euler_lock.luau).
pub fn orientation(matrix: &Mat3) -> Vec3 {
    let (x, y, z) = lune_roblox::datatypes::types::float32::to_euler("YXZ", &rows_of(matrix));
    Vec3::new(x.to_degrees(), y.to_degrees(), z.to_degrees())
}

/// A BasePart's Orientation and Rotation as a client reads them: each angle to the nearest thousandth of a degree, a half
/// rounded up (-0.0004 reads 0, -0.00051 reads -0.001; measured, tools/parity/probes/euler_lock.luau `read`); an
/// Attachment's are not rounded.
pub fn part_degrees(degrees: Vec3) -> Vec3 {
    let round = |angle: f32| (((angle as f64) * 1000.0 + 0.5).floor() / 1000.0) as f32;
    Vec3::new(round(degrees.x), round(degrees.y), round(degrees.z))
}

/// The rotation an Orientation write makes of degrees (Ry * Rx * Rz): [`from_degrees`] "YXZ".
pub fn from_orientation(degrees: Vec3) -> Mat3 {
    let (sx, cx, sy, cy, sz, cz) = sines(degrees);
    // (float32::from_euler("YXZ") written out: (Ry Rx) Rz with its sparse product's terms, in its order)
    let (a01, a02, a21, a22) = (sy * sx, sy * cx, cy * sx, cy * cx);
    mat3_of_rows([
        [cy * cz + a01 * sz, cy * -sz + a01 * cz, a02],
        [cx * sz, cx * cz, -sx],
        [-sy * cz + a21 * sz, -sy * -sz + a21 * cz, a22],
    ])
}

/// The sines and cosines of degrees times float32 pi over 180 (x, y, z): the radians an Orientation or Rotation write takes
fn sines(degrees: Vec3) -> (f32, f32, f32, f32, f32, f32) {
    let radians = |angle: f32| angle * std::f32::consts::PI / 180.0;
    let (x, y, z) = (radians(degrees.x), radians(degrees.y), radians(degrees.z));
    (x.sin(), x.cos(), y.sin(), y.cos(), z.sin(), z.cos())
}

/// The rotation a part's or an attachment's Orientation ("YXZ") or Rotation ("XYZ") write makes of its degrees: each angle times
/// float32 pi over 180, in that order, into the datatype's own Euler constructor (lune_roblox's float32::from_euler, which
/// CFrame.fromOrientation and CFrame.Angles call with the radians a script gives). Measured to the bit on a 0.747 playing client and
/// a server, two sessions each (2026-12-03, 200 writes of each from -400 to 400 degrees, the quarter turns and 89.99 / 90.01 among
/// them): `fromOrientation(math.rad(x), ...)` of the same degrees matches 52 of the 200 part writes, this 200 (glam's Mat3 products
/// of degrees times pi / 180 matched 44).
/// ([`from_orientation`] and [`from_rotation_xyz`] write the two orders out, operation for operation: lune's sparse product cost
/// a part's Orientation write 13 % more instructions; frame::tests::degrees_match_the_euler_constructor holds them to it.)
pub fn from_degrees(order: &str, degrees: Vec3) -> Mat3 {
    match order {
        "YXZ" => from_orientation(degrees),
        "XYZ" => from_rotation_xyz(degrees),
        _ => {
            let radians = |angle: f32| angle * std::f32::consts::PI / 180.0;
            mat3_of_rows(lune_roblox::datatypes::types::float32::from_euler(order, radians(degrees.x), radians(degrees.y), radians(degrees.z)))
        }
    }
}

/// A rotation of rows as glam's (column-major) matrix
#[doc(hidden)]
pub fn mat3_of_rows(rows: [[f32; 3]; 3]) -> Mat3 {
    Mat3::from_cols(Vec3::new(rows[0][0], rows[1][0], rows[2][0]), Vec3::new(rows[0][1], rows[1][1], rows[2][1]), Vec3::new(rows[0][2], rows[1][2], rows[2][2]))
}

/// `CFrame:ToEulerAnglesXYZ()` in degrees (Rx * Ry * Rz), as [`orientation`] decomposes
pub fn rotation_xyz(matrix: &Mat3) -> Vec3 {
    let (x, y, z) = lune_roblox::datatypes::types::float32::to_euler("XYZ", &rows_of(matrix));
    Vec3::new(x.to_degrees(), y.to_degrees(), z.to_degrees())
}

/// The rotation a Rotation write makes of degrees (Rx * Ry * Rz): [`from_degrees`] "XYZ".
pub fn from_rotation_xyz(degrees: Vec3) -> Mat3 {
    let (sx, cx, sy, cy, sz, cz) = sines(degrees);
    // (float32::from_euler("XYZ") written out: (Rx Ry) Rz with its sparse product's terms, in its order)
    let (b10, b20) = (-sx * -sy, cx * -sy);
    mat3_of_rows([
        [cy * cz, cy * -sz, sy],
        [b10 * cz + cx * sz, b10 * -sz + cx * cz, -sx * cy],
        [b20 * cz + sx * sz, b20 * -sz + sx * cz, cx * cy],
    ])
}

/// `CFrame.fromMatrix(position, right, up)`: the back vector completes them, as Roblox does.
pub fn from_axes(position: Vec3, right: Vec3, up: Vec3) -> Affine3A {
    let right = right.normalize_or(Vec3::X);
    let back = right.cross(up).normalize_or(Vec3::Z);
    let up = back.cross(right);
    Affine3A::from_mat3_translation(Mat3::from_cols(right, up, back), position)
}

/// How short an Attachment's written axis may be, and the cross of its two axes, before the write is refused (studs)
const AXIS_MIN: f32 = 1e-4;

/// A vector times the inverse of its length, in float32; one that is not a number as it is
fn unit(v: Vec3) -> Vec3 {
    let length = v.dot(v);
    if length > 0.0 { v * (1.0 / length.sqrt()) } else { v }
}

/// An Attachment's unit vector: [`unit`] twice, the client's own way to one. Measured to the bit (a 0.747 playing client and a
/// server, two sessions each, 2026-12-03: 320 CFrame writes of turned frames with scaled and leaning columns, 200 Orientation and
/// 200 Rotation writes, 80 WorldCFrame writes): once matches 183 of the 320, three times 145 of the Orientation writes, twice every
/// one; (1, 1, 0) makes 0.70710683, where once makes 0.70710677.
fn unit_twice(v: Vec3) -> Vec3 {
    unit(unit(v))
}

/// The frame a client makes of a first axis `x` and a second `y` (unit already where it is): `y` less its part along `x`, made
/// unit ([`unit_twice`]), and Z = X x Y
fn axes_frame(x: Vec3, y: Vec3, position: Vec3) -> Affine3A {
    let along = x.dot(y);
    let y = unit_twice(y - along * x);
    Affine3A::from_mat3_translation(Mat3::from_cols(x, y, x.cross(y)), position)
}

/// An Attachment's frame with its Axis written, as a client writes it (a 0.747 playing client and a server, two sessions each
/// round: tools/parity/probes/attachment_axes.luau): an axis shorter than 1e-4 leaves the frame as it was (9.9e-5 does, 1.01e-4
/// does not; not-a-number is written), and so does one equal to the Axis it has (-0 for 0 too: the client keeps a value a write
/// equals, dom.rs exchange); else X is the axis made unit ([`unit_twice`]), the old SecondaryAxis less its part along X makes Y,
/// and Z = X x Y; where X x the old SecondaryAxis is shorter than 1e-4, Y is the old back vector x X instead, its zeros all +0
/// (measured: 1,024 written axes along the old SecondaryAxis, every sign of their zeros). The position stays.
pub fn with_axis(transform: &Affine3A, axis: Vec3) -> Affine3A {
    axis_taken(transform, axis).unwrap_or(*transform)
}

/// [`with_axis`]'s frame, None where the axis is refused or equals the one held
fn axis_taken(transform: &Affine3A, axis: Vec3) -> Option<Affine3A> {
    if axis.length() < AXIS_MIN || axis == Vec3::from(transform.matrix3.x_axis) {
        return None;
    }
    let x = unit_twice(axis);
    let old_y = Vec3::from(transform.matrix3.y_axis);
    let position = translation(transform);
    if x.cross(old_y).length() < AXIS_MIN {
        // (+ 0.0 makes a -0 +0 and leaves every other value as it is)
        let y = unit_twice(Vec3::from(transform.matrix3.z_axis).cross(x) + Vec3::ZERO);
        return Some(Affine3A::from_mat3_translation(Mat3::from_cols(x, y, x.cross(y)), position));
    }
    Some(axes_frame(x, old_y, position))
}

/// Studio 0.751, studio_physics_align_axes: changing PrimaryAxis discards the old twist.
/// Complete the frame from the less parallel of world Y and Z, preferring Z on a tie.
pub fn with_primary_axis(transform: &Affine3A, axis: Vec3) -> Affine3A {
    if axis == Vec3::ZERO || !axis.is_finite() { return *transform; }
    let x = unit(axis);
    if x == Vec3::from(transform.matrix3.x_axis) { return *transform; }
    let (right, back) = (Vec3::Z.cross(x), x.cross(Vec3::Y));
    let (y, z) = if right.length_squared() >= back.length_squared() {
        let y = unit(right);
        (y, x.cross(y))
    } else {
        let z = unit(back);
        (z.cross(x), z)
    };
    Affine3A::from_mat3_translation(Mat3::from_cols(x, y, z), translation(transform))
}

/// AlignOrientation exposes the cross of the previous and new secondary axes as CFrame.ZVector.
/// The mover builds its rotation from the two goal axes (Studio 0.751, studio_physics_constraint_motion).
pub fn with_goal_secondary_axis(transform: &Affine3A, secondary: Vec3) -> Affine3A {
    let (x, before) = (Vec3::from(transform.matrix3.x_axis), Vec3::from(transform.matrix3.y_axis));
    if secondary == before || !secondary.is_finite() { return *transform; }
    let projected = secondary - x * secondary.dot(x);
    if projected.length() <= AXIS_MIN { return *transform; }
    let y = unit(projected);
    Affine3A::from_mat3_translation(Mat3::from_cols(x, y, before.cross(y)), translation(transform))
}

/// An Attachment's frame with its SecondaryAxis written (as [`with_axis`] was measured): X stays; while X x the axis is shorter
/// than 1e-4 (an axis that short, or that near X: the cross itself is measured, 3e-5 square to X is refused, 1e-4 taken, as is
/// 1e-4 off a unit axis along X), or the axis equals the SecondaryAxis it has, the frame stays as it was; else the axis less its
/// part along X makes Y and Z = X x Y.
pub fn with_secondary_axis(transform: &Affine3A, secondary: Vec3) -> Affine3A {
    secondary_checked(transform, secondary, Vec3::from(transform.matrix3.x_axis))
}

/// [`with_secondary_axis`] with the axis its refusal is checked against: X, or the Axis a CFrame write gave ([`attachment_stored`])
fn secondary_checked(transform: &Affine3A, secondary: Vec3, against: Vec3) -> Affine3A {
    if against.cross(secondary).length() < AXIS_MIN || secondary == Vec3::from(transform.matrix3.y_axis) {
        return *transform;
    }
    axes_frame(Vec3::from(transform.matrix3.x_axis), secondary, translation(transform))
}

/// What an Attachment (a Bone too) stores when `written` is written to its CFrame over `held`: the written position, then its X
/// column as an Axis write ([`with_axis`]) and its Y column as a SecondaryAxis write ([`with_secondary_axis`]), so the third
/// column is dropped, each refusal keeps that axis, and a frame of neither keeps the old rotation. Measured on a 0.747 playing
/// client and a server, two sessions each (2026-12-03): 320 turned frames with scaled and leaning columns, 3,072 signed
/// permutations with every sign of their zeros (fresh attachments, parented and not), zero, short, parallel, not-a-number and
/// infinite columns over a turned frame (the position always taken: a zero matrix leaves the old rotation at the new position),
/// all to the bit; its Orientation and Rotation writes store their rotation ([`from_degrees`]) the same way, and a WorldCFrame
/// write its parent's inverse times it ([`object_space`]). The SecondaryAxis's refusal is checked against the written X column made
/// unit without float32's range, when the Axis took it, else against the X kept: an X column 1e20 long makes X zero (its length
/// squared passes the range) and the Y column is still taken; a frame whose columns are 1e-3 or 1e-4 long is taken whole
/// (measured, both).
pub fn attachment_stored(held: &Affine3A, written: &Affine3A) -> Affine3A {
    attachment_store(held, written, None).0
}

/// [`attachment_stored`], and whether the SecondaryAxis step refused the written Y column (a write that fires no SecondaryAxis or
/// WorldSecondaryAxis Changed: Studio 0.751, tools/parity/probes/cframe_stores.luau `events y-zero`, `events y-is-x`). With
/// `world`, the WorldCFrame as written (`written` its parent's inverse times it): where the Axis took the X column, the Y column's
/// refusal is checked between the world columns as written, which the float steps into the parent's space do not move (Studio
/// 0.751 takes a world Y column leaning exactly 1e-4 off X through a turned parent, where the local columns' cross reads 9.99896e-5:
/// `edge y-lean 0.0001`).
pub fn attachment_store(held: &Affine3A, written: &Affine3A, world: Option<&Affine3A>) -> (Affine3A, bool) {
    let moved = with_translation(held, translation(written));
    let axis = Vec3::from(written.matrix3.x_axis);
    let secondary = Vec3::from(written.matrix3.y_axis);
    let unit = |axis: Vec3| (axis.as_dvec3() / axis.as_dvec3().length()).as_vec3();
    let (turned, against, checked) = match (axis_taken(&moved, axis), world) {
        (Some(turned), Some(world)) => (turned, unit(Vec3::from(world.matrix3.x_axis)), Vec3::from(world.matrix3.y_axis)),
        (Some(turned), None) => (turned, unit(axis), secondary),
        (None, _) => (moved, Vec3::from(moved.matrix3.x_axis), secondary),
    };
    if against.cross(checked).length() < AXIS_MIN {
        return (turned, true);
    }
    // (then as secondary_checked: the SecondaryAxis it has leaves the frame)
    if secondary == Vec3::from(turned.matrix3.y_axis) {
        return (turned, false);
    }
    (axes_frame(Vec3::from(turned.matrix3.x_axis), secondary, translation(&turned)), false)
}

/// `parent:VectorToObjectSpace(v)` in a client's float order: each column of the rotation dotted with `v`
pub fn vector_to_object(parent: &Affine3A, v: Vec3) -> Vec3 {
    let turned = lune_roblox::datatypes::types::float32::mat_t_vec(&rows_of(&parent.matrix3.into()), [v.x, v.y, v.z]);
    Vec3::new(turned[0], turned[1], turned[2])
}

/// `parent:Inverse() * world` in a client's float order (lune_roblox's CFrame: the inverse is the transposed rotation with the
/// position `-(Rᵀ p)`, a product takes each row dot a column left to right and adds the position last), which an attachment's
/// WorldCFrame write stores (measured, 80 writes through a turned part, 2026-12-03: glam's inverse matched none)
pub fn object_space(parent: &Affine3A, world: &Affine3A) -> Affine3A {
    use lune_roblox::datatypes::types::float32;
    let (p, r) = (translation(parent), rows_of(&parent.matrix3.into()));
    let t = float32::transpose(&r);
    let inverse_p = [0, 1, 2].map(|i| 0.0 - ((t[i][0] * p.x + t[i][1] * p.y) + t[i][2] * p.z));
    let (wp, wr) = (translation(world), rows_of(&world.matrix3.into()));
    let local_p = float32::mat_vec(&t, [wp.x, wp.y, wp.z]);
    let rotation = float32::mat_mul(&t, &wr);
    Affine3A::from_mat3_translation(mat3_of_rows(rotation), Vec3::new(local_p[0] + inverse_p[0], local_p[1] + inverse_p[1], local_p[2] + inverse_p[2]))
}

pub fn with_translation(transform: &Affine3A, position: Vec3) -> Affine3A {
    Affine3A { matrix3: transform.matrix3, translation: Vec3A::from(position) }
}
