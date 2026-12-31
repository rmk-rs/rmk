//! Keyboard sleep state.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

/// How much power the keyboard may save right now, from most to least
/// responsive. A split central sends it to its peripherals, a keyboard to its
/// dongle and, over Rynk, to the host.
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub enum SleepState {
    /// The user is typing: every event needs minimal latency.
    #[default]
    Active,
    /// The user paused, and a host is listening or may connect soon.
    Idle,
    /// The user is gone past the sleep timeout, and a host is listening or may
    /// connect soon.
    Sleep,
    /// The user paused, and no host is listening: none is connected or
    /// advertised to, or it is suspended.
    Dormant,
}

impl SleepState {
    /// Whether nobody needs a fast response: the user is gone or no host listens.
    pub fn is_sleeping(self) -> bool {
        match self {
            SleepState::Active | SleepState::Idle => false,
            SleepState::Sleep | SleepState::Dormant => true,
        }
    }
}
