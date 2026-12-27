//! What the crate `services` has of `world::physics::humanoid`, which itself is in `motion`

use super::*;
use crate::world::humanoid::in_services::FALLING_DOWN;
use crate::world::humanoid::in_services::FLYING;
use crate::world::humanoid::in_services::GETTING_UP;
use crate::world::humanoid::in_services::PHYSICS;
use crate::world::humanoid::in_services::PLATFORM_STANDING;
use crate::world::humanoid::in_services::RAGDOLL;
use crate::world::humanoid::in_services::SEATED;
use glam::Vec3;

/// Accepted input captured at the Humanoid's state step. Script writes in PreSimulation
/// first drive the rig on the next frame, as in measure-humanoid/walking and jump-arc.
#[doc(hidden)]
pub struct Input {
    #[doc(hidden)]
    pub id: InstanceId, #[doc(hidden)] pub root: InstanceId, #[doc(hidden)] pub state: u8, #[doc(hidden)] pub can_support: bool, #[doc(hidden)] pub walk: WalkInput,
    #[doc(hidden)]
    pub legs: [Option<InstanceId>; 2], #[doc(hidden)] pub is_r15: bool, #[doc(hidden)] pub power_mode: bool, #[doc(hidden)] pub jump: f32,
}

/// Methods of `Drive` that need what only this crate and those above it have
#[doc(hidden)]
pub trait DriveInServices: ::core::marker::Sized {
    fn driven(self) -> bool;
}

impl DriveInServices for Drive {
    fn driven(self) -> bool { !matches!(self.state, DEAD | PHYSICS | SEATED | PLATFORM_STANDING | RAGDOLL | FALLING_DOWN) }
}

/// Methods of `Feedback` that need what only this crate and those above it have
#[doc(hidden)]
pub trait FeedbackInServices: ::core::marker::Sized {
    fn next(self, state: u8, disabled: u32) -> Option<u8>;
}

impl FeedbackInServices for Feedback {
    fn next(self, state: u8, disabled: u32) -> Option<u8> {
        // Studio 0.747 state-requests, ordered state-transitions, ledge-to-floor and E09:
        // the upright trip lasted 2.996–3.029 s. Landed occupied two 60-Hz steps in E09.
        let to = match state {
            RUNNING | FREEFALL if self.water && disabled & (1 << SWIMMING) == 0 => SWIMMING,
            RUNNING | FREEFALL if self.ladder && disabled & (1 << CLIMBING) == 0 => CLIMBING,
            FALLING_DOWN if self.age >= 3.0 - 1e-5 => GETTING_UP,
            // ragdoll-threshold: either speed at 1 recovered, 1.005 held. Two 0.8
            // components on one vector held, but separate linear and angular 0.8s recovered.
            RAGDOLL if self.speed <= 1.0 && self.spin <= 1.0 => GETTING_UP,
            // Both unsupported ragdoll-threshold controls recovered to Running one
            // sample after GettingUp. They returned to Freefall on the following sample.
            // (GettingUp ends by where the root stands: world/humanoid.rs STANDS)
            JUMPING => FREEFALL,
            FREEFALL if self.ground => LANDED,
            LANDED if self.landing <= 0.0 => RUNNING,
            RUNNING if self.sampled && !self.ground && self.airborne >= 0.1 => FREEFALL,
            FLYING if self.ground => RUNNING,
            SWIMMING if !self.water => GETTING_UP,
            CLIMBING if !self.ladder => RUNNING,
            _ => return None,
        };
        (disabled & (1 << to) == 0).then_some(to)
    }
}

/// Methods of `Rig` that need what only this crate and those above it have
#[doc(hidden)]
pub trait RigInServices: ::core::marker::Sized {
    /// Whether the water carries it: a Swimming asked for on land lasts one step and stands as Running does.
    fn swims(&self) -> bool;
    fn observe(&self, step: &Step<'_>, body: BodyId, pose: Pose) -> (floor::Observation, Option<climb::Ladder>);
}

impl RigInServices for Rig {
    fn swims(&self) -> bool { self.drive.state == SWIMMING && self.feedback.water }

    fn observe(&self, step: &Step<'_>, body: BodyId, pose: Pose) -> (floor::Observation, Option<climb::Ladder>) {
        let drive = self.drive;
        // All 784 inside/outside preparations in climb-attach-range agreed.
        // Turning the root away prevented attachment even when Move pointed in.
        let climbs = matches!(drive.state, CLIMBING | RUNNING | FREEFALL);
        let front = if climbs { climb::reach(drive.is_r15, true) } else { 0.0 };
        let senses = !matches!(drive.state, PHYSICS | SEATED | PLATFORM_STANDING) && !self.swims()
            && (drive.state != DEAD || self.material_frame != Some(step.state.sched.frame))
            && drive.seeks_floor();
        let reach = drive.material_reach(true).max(drive.clearance);
        let footprint = Footprint::from_pose(pose, drive.size, reach, front);
        let observation = if senses && reach > 0.0 {
            let can_step = drive.state == RUNNING && self.support_speed.is_some();
            let direction = drive.walk.scaled();
            let sample_ledge = drive.state == RUNNING && self.material_frame != Some(step.state.sched.frame);
            footprint.sense(step, body, self.sensor, direction.normalize_or_zero(), can_step, sample_ledge && direction != Vec3::ZERO, sample_ledge)
        } else { floor::Observation::default() };
        let ladder = if observation.possible_ladder || drive.state == CLIMBING || !senses && climbs {
            let sample_floor = observation.wall_floor.filter(|&y| {
                let rise = pose.pos.y - y - drive.clearance;
                !drive.is_r15 && drive.state != FREEFALL && drive.can_support && pose.rot.y_axis.y == 1.0 && rise.abs() <= 0.0001
            });
            climb::find(step, body, &footprint, drive.clearance, drive.is_r15, self.sensor, sample_floor)
        } else { None };
        (observation, ladder)
    }
}
