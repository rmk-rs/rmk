//! Sticky profile endpoint types.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use crate::sticky::StickyProfile;

/// Request payload for `SetStickyProfile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct SetStickyProfileRequest {
    pub index: u8,
    pub config: StickyProfile,
}
