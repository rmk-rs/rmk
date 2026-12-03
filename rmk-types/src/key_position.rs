//! Physical key position and hand assignment types shared across RMK crates.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

/// A physical key coordinate in the keyboard matrix.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, MaxSize, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct KeyPos {
    pub row: u8,
    pub col: u8,
}

/// Hand assignment for a physical key position.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
#[repr(u8)]
pub enum Hand {
    #[default]
    Unknown,
    Left,
    Right,
    Bilateral,
}

impl Hand {
    /// Whether two keys sit on the same hand for unilateral-tap decisions.
    ///
    /// Only `Left`/`Left` and `Right`/`Right` qualify. `Unknown` keys and
    /// `Bilateral` keys (which are deliberately exempt from same-hand rules)
    /// always return `false`, even when paired with themselves.
    pub fn is_same_side(self, other: Hand) -> bool {
        matches!((self, other), (Hand::Left, Hand::Left) | (Hand::Right, Hand::Right))
    }
}
