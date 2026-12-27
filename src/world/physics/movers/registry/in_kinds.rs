//! What the crate `kinds` has of `world::physics::movers::registry`, which itself is in `engine`

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Launch { #[doc(hidden)] pub fired: bool, #[doc(hidden)] pub reached: bool }
