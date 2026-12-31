//! Auto mouse layer entries.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use crate::key_group::KeyGroup;

/// Owned auto mouse layer entry used by host APIs and flash storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct AutoMouseLayer {
    /// Pointing device this entry applies to; `None` covers devices no other entry names.
    pub device_id: Option<u8>,
    /// Layer activated by cursor motion.
    pub target_layer: u8,
    /// Milliseconds without motion before the layer is deactivated; at least 1.
    pub timeout_ms: u32,
    /// Minimum X/Y delta that counts as motion; at least 1.
    pub threshold: u16,
    /// Whether pressing a key outside `deactivate_except` deactivates the layer at once.
    pub deactivate_on_key: bool,
    pub deactivate_except: KeyGroup,
    /// Whether key presses that keep the layer active restart the timeout.
    pub reset_timeout_on_key: bool,
}
