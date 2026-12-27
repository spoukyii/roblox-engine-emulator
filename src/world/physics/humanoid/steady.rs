//! Advance an isolated walker after its first ordinary substep has already reproduced
//! the incoming velocity exactly. The remainder of the frame must lie on the same
//! stationary box face, clear of contacts, edges, other mechanisms and changes of input.
use glam::{Quat, Vec3};
use crate::InstanceId;
use super::super::body::{Bodies, BodyId};


#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Rider {
    #[doc(hidden)]
    pub body: BodyId,
    #[doc(hidden)]
    pub root: InstanceId,
    #[doc(hidden)]
    pub floor: InstanceId,
    #[doc(hidden)]
    pub size: Vec3,
    #[doc(hidden)]
    pub reach: f32,
    /// Number of fine ticks integrated by the first update.
    #[doc(hidden)]
    pub width: usize,
    #[doc(hidden)]
    pub turning: Option<usize>,
}

#[derive(Clone, Copy, PartialEq)]
#[doc(hidden)]
pub enum Mode { Ordinary, Advance, Verify }

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct BodyState { #[doc(hidden)] pub position: Vec3, orientation: Quat, #[doc(hidden)] pub linear: Vec3, angular: Vec3 }

impl BodyState {
    #[doc(hidden)]
    pub fn read(b: &Bodies, i: BodyId) -> Self {
        Self { position: b.pos[i], orientation: b.rot[i], linear: b.velocity.linear[i], angular: b.velocity.spin[i] }
    }

    #[doc(hidden)]
    pub fn bits(self) -> ([u32; 3], [u32; 4], [u32; 3], [u32; 3]) {
        (self.position.to_array().map(f32::to_bits), self.orientation.to_array().map(f32::to_bits),
            self.linear.to_array().map(f32::to_bits), self.angular.to_array().map(f32::to_bits))
    }
}

#[doc(hidden)]
pub struct Steady {
    #[doc(hidden)]
    pub mode: Mode,
    #[doc(hidden)]
    pub frame: Option<u64>,
    #[doc(hidden)]
    pub riders: Vec<Rider>,
    #[doc(hidden)]
    pub expected: Vec<BodyState>,
    #[doc(hidden)]
    pub verified_frames: u64,
}

impl Steady {
    pub fn new() -> Self {
        let mode = match crate::env_track::var(crate::env_track::Key::R_ENGINE_HUMANOID_STEADY).as_deref() {
            Some("0" | "off") => Mode::Ordinary,
            Some("verify") => Mode::Verify,
            _ => Mode::Advance,
        };
        Self { mode, frame: None, riders: Vec::new(), expected: Vec::new(), verified_frames: 0 }
    }

    pub fn first_emission(&mut self, frame: u64) -> bool {
        if self.mode == Mode::Ordinary || self.frame == Some(frame) { return false; }
        self.frame = Some(frame);
        self.riders.clear();
        true
    }

    pub fn ordinary_rows(&self) -> bool { self.mode != Mode::Advance }

    #[doc(hidden)]
    pub fn verify(&mut self) { self.mode = Mode::Verify; }

    #[doc(hidden)]
    pub fn use_ordinary_solver(&mut self, ordinary: bool) {
        self.mode = if ordinary { Mode::Ordinary } else { Mode::Advance };
    }

    #[doc(hidden)]
    pub fn check(&mut self, b: &Bodies) {
        if self.expected.is_empty() { return; }
        for (i, expected) in self.expected.drain(..).enumerate() {
            assert_eq!(expected.bits(), BodyState::read(b, i).bits(), "steady Humanoid frame {:?}, body {i}", self.frame);
        }
        self.verified_frames += 1;
    }
}
