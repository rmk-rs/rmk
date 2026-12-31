//! Auto mouse layer endpoint types.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use crate::auto_mouse_layer::AutoMouseLayer;

/// Request payload for `SetAutoMouseLayer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct SetAutoMouseLayerRequest {
    pub index: u8,
    pub config: AutoMouseLayer,
}
