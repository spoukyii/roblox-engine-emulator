//! What the crate `kinds` has of `world::humanoid`, which itself is in `motion`

use super::*;

#[doc(hidden)]
pub const JUMPING: u8 = 3;
#[doc(hidden)]
pub const RUNNING: u8 = 8;
#[doc(hidden)]
pub const CLIMBING: u8 = 12;

/// One Humanoid's state machine, kept from its first step or call on.
#[doc(hidden)]
pub struct Kept {
    /// Listed for the step ([`Humanoids::placed`])
    #[doc(hidden)]
    pub placed: bool,
    #[doc(hidden)]
    pub state: u8,
    /// Not stepped with a root since it came into the Workspace
    #[doc(hidden)]
    pub fresh: bool,
    /// First FloorMaterial read before the state machine has stepped.
    #[doc(hidden)]
    pub floor_sampled: bool,
    /// This side moves it (module documentation)
    #[doc(hidden)]
    pub owned: bool,
    /// Its Health was above 0 at this step, and at the one before: only then does a death break its joints
    #[doc(hidden)]
    pub healthy: [bool; 2],
    /// ChangeState's request, for the next step
    #[doc(hidden)]
    pub asked: Option<u8>,
    /// Seen alive: what can die
    #[doc(hidden)]
    pub lived: bool,
    /// Its neck was there at the last step
    #[doc(hidden)]
    pub neck: bool,
    /// Its neck is there now or was at the step before, with RequiresNeck on: only then does a death break its joints
    #[doc(hidden)]
    pub necked: bool,
    /// The root and the neck (torso, head, joint) last found, kept while they still are what they were
    #[doc(hidden)]
    pub root: Option<InstanceId>,
    #[doc(hidden)]
    pub joint: Option<[InstanceId; 3]>,
    /// The state ChangeState set while EvaluateStateMachine is off
    #[doc(hidden)]
    pub unevaluated: Option<u8>,
    /// SetStateEnabled's switched-off states, a bit each
    #[doc(hidden)]
    pub disabled: u32,
    #[doc(hidden)]
    pub walk: Option<Walk>,
    /// Jump is set: the property as property_changed keeps it, read at each step
    #[doc(hidden)]
    pub jump: bool,
    /// The server set that Jump, not this client
    #[doc(hidden)]
    pub jump_sent: bool,
    /// Jumped off its seat on its player's client, whose server still says Seated
    #[doc(hidden)]
    pub left_seat: bool,
    /// MoveDirection is not none (Move alone sets it)
    #[doc(hidden)]
    pub moving: bool,
    #[doc(hidden)]
    pub move_fraction: f32,
}

impl Default for Kept {
    fn default() -> Self {
        Kept { placed: false, state: RUNNING, fresh: true, floor_sampled: false, owned: false, healthy: [false; 2], asked: None, lived: false, neck: false, necked: false, root: None, joint: None, unevaluated: None, disabled: 0, walk: None, jump: false, jump_sent: false, left_seat: false, moving: false, move_fraction: 1.0 }
    }
}

impl Kept {
    #[doc(hidden)]
    pub fn enabled(&self, state: u8) -> bool {
        self.disabled & (1 << state) == 0
    }
}

/// A MoveTo under way.
#[doc(hidden)]
pub struct Walk {
    /// The seconds stepped
    #[doc(hidden)]
    pub time: f64,
    /// The root it was last stepped with, or asked with
    #[doc(hidden)]
    pub root: Option<InstanceId>,
}

/// A Humanoid that died in the Workspace, and the head its model had when last looked for.
#[doc(hidden)]
pub struct Corpse {
    #[doc(hidden)]
    pub id: InstanceId,
    #[doc(hidden)]
    pub holder: Option<InstanceId>,
    #[doc(hidden)]
    pub head: Option<InstanceId>,
    /// A part of the model came, left or took another name since
    #[doc(hidden)]
    pub stale: bool,
    /// The count of joints listed when its model's were last broken ([`joints::listings`])
    #[doc(hidden)]
    pub joints: u64,
}
