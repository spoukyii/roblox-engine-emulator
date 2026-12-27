//! What the crate `kinds` has of `world::physics::humanoid`, which itself is in `motion`

use super::*;
use glam::Vec3;

#[doc(hidden)]
pub struct Names {
    #[doc(hidden)]
    pub size: NameId, #[doc(hidden)] pub hip: NameId, #[doc(hidden)] pub walk_speed: NameId, #[doc(hidden)] pub auto_rotate: NameId, #[doc(hidden)] pub slope: NameId,
    #[doc(hidden)]
    pub strafing: NameId,
    #[doc(hidden)]
    pub material: NameId, #[doc(hidden)] pub floor: NameId, #[doc(hidden)] pub air: EnumItemId, #[doc(hidden)] pub gravity: NameId, #[doc(hidden)] pub group: NameId,
    #[doc(hidden)]
    pub seat: crate::ClassId, #[doc(hidden)] pub vehicle_seat: crate::ClassId, #[doc(hidden)] pub truss: crate::ClassId,
    #[doc(hidden)]
    pub velocity: NameId, #[doc(hidden)] pub angular_velocity: NameId, #[doc(hidden)] pub cframe: NameId, #[doc(hidden)] pub running: NameId, #[doc(hidden)] pub climbing: NameId, #[doc(hidden)] pub swimming: NameId,
}

impl Names {
    #[doc(hidden)]
    pub fn new(r: &Reflection) -> Option<Self> {
        Some(Self { strafing: r.name_id("UseStrafingAnimations")?, size: r.name_id("Size")?, hip: r.name_id("HipHeight")?, walk_speed: r.name_id("WalkSpeed")?,
            auto_rotate: r.name_id("AutoRotate")?, slope: r.name_id("MaxSlopeAngle")?, material: r.name_id("Material")?,
            floor: r.name_id("FloorMaterial")?, air: r.enum_item("Material", "Air")?, gravity: r.name_id("Gravity")?, group: r.name_id("CollisionGroupId")?,
            seat: r.class_id("Seat")?, vehicle_seat: r.class_id("VehicleSeat")?, truss: r.class_id("TrussPart")?,
            velocity: r.name_id("AssemblyLinearVelocity")?, angular_velocity: r.name_id("AssemblyAngularVelocity")?, cframe: r.name_id("CFrame")?,
            running: r.name_id("Running")?, climbing: r.name_id("Climbing")?, swimming: r.name_id("Swimming")?,
        })
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
#[doc(hidden)]
pub struct WalkInput {
    #[doc(hidden)]
    pub direction: Vec3,
    #[doc(hidden)]
    pub strength: f32,
    /// The angle the frame turned the root to face the camera (UserGameSettings.RotationType CameraRelative), else None
    #[doc(hidden)]
    pub face: Option<f32>,
}

impl WalkInput {
    #[doc(hidden)]
    pub fn scaled(self) -> Vec3 { self.direction * self.strength }

    #[doc(hidden)]
    pub fn velocity(self, speed: f32) -> Vec3 {
        // All eight velocity-rounding inputs distinguished this multiplication order.
        (self.direction * speed) * self.strength
    }
}

#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub struct Drive {
    #[doc(hidden)]
    pub root: InstanceId, #[doc(hidden)] pub state: u8, #[doc(hidden)] pub can_support: bool, #[doc(hidden)] pub walk: WalkInput, #[doc(hidden)] pub speed: f32, #[doc(hidden)] pub size: Vec3,
    #[doc(hidden)]
    pub clearance: f32, #[doc(hidden)] pub rotates: bool, #[doc(hidden)] pub slope_cos: f32, #[doc(hidden)] pub launch: f32, #[doc(hidden)] pub is_r15: bool, #[doc(hidden)] pub gravity: f32,
}

impl Drive {
    #[doc(hidden)]
    pub fn material_reach(self, tracking: bool) -> f32 {
        material_reach(self.is_r15, tracking, self.clearance, self.size.y)
    }

    /// Whether the body looks for a floor at all. An R15 whose HipHeight is exactly 0 never finds the one it drops towards, though a
    /// thousandth of a stud more or less does (studio_humanoid_standing). Studio also holds one that starts at rest at exactly half its
    /// root's height, until it moves; here it falls at once.
    #[doc(hidden)]
    pub fn seeks_floor(self) -> bool {
        !self.is_r15 || self.clearance != self.size.y * 0.5
    }
}

#[doc(hidden)]
pub fn material_reach(is_r15: bool, tracking: bool, clearance: f32, root_height: f32) -> f32 {
    // vertical-reach and reach-dimensions: acquisition and retention differed
    // on both rigs. These fits include short and tall roots and changed R6 legs.
    // An R15 with a negative HipHeight finds the floor from as far as an R6 of its standing height does: 14 of 14 boundaries, for roots
    // 1, 2 and 4 studs tall on a client and a server. How far it keeps one was not measured apart.
    if is_r15 && clearance < root_height * 0.5 { return 1.4 * clearance - 0.05 * root_height; }
    let (target, root) = match (is_r15, tracking) {
        (false, false) => (1.4, -0.05),
        (false, true) => (1.8, -0.25),
        (true, false) => (1.4, 0.6),
        (true, true) => (1.8, 0.4),
    };
    target * clearance + root * root_height
}

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Feedback {
    #[doc(hidden)]
    pub ground: bool,
    #[doc(hidden)]
    pub airborne: f32,
    #[doc(hidden)]
    pub age: f32,
    /// Time left in Landed, including the callback that entered it.
    #[doc(hidden)]
    pub landing: f32,
    #[doc(hidden)]
    pub speed: f32,
    #[doc(hidden)]
    pub spin: f32,
    #[doc(hidden)]
    pub sampled: bool,
    #[doc(hidden)]
    pub seat: Option<InstanceId>,
    #[doc(hidden)]
    pub ladder: bool,
    /// Its torso is in Terrain water ([`swim::in_water`]), as of the Humanoid's last state step.
    #[doc(hidden)]
    pub water: bool,
}
