//! Auto Shift configuration shared across firmware, storage, and host protocol layers.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use crate::key_group::BuiltinKeyGroup;

/// Auto shift: a plain key matching `keys` shifts when held for `timeout_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct AutoShiftConfig {
    pub enabled: bool,
    pub timeout_ms: u16,
    pub modifiers: bool,
    pub repeat: bool,
    pub no_auto_repeat: bool,
    pub keys: BuiltinKeyGroup,
}

impl AutoShiftConfig {
    /// Built-in key groups applicable to Auto Shift (plain keyboard keys and hands).
    pub const ALLOWED_KEYS: BuiltinKeyGroup = BuiltinKeyGroup::ALPHA
        .union(BuiltinKeyGroup::NUMBER)
        .union(BuiltinKeyGroup::SYMBOL)
        .union(BuiltinKeyGroup::NAVIGATION)
        .union(BuiltinKeyGroup::LEFT_HAND)
        .union(BuiltinKeyGroup::RIGHT_HAND);

    /// Whether the timeout and key-group bits (including reserved wire bits) are valid.
    pub const fn is_valid(self) -> bool {
        self.timeout_ms != 0 && (self.keys.into_bits() & !Self::ALLOWED_KEYS.into_bits()) == 0
    }
}

impl Default for AutoShiftConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout_ms: 175,
            modifiers: false,
            repeat: false,
            no_auto_repeat: false,
            keys: BuiltinKeyGroup::ALPHA
                .union(BuiltinKeyGroup::NUMBER)
                .union(BuiltinKeyGroup::SYMBOL),
        }
    }
}
