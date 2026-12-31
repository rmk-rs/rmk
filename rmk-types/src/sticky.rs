//! Sticky key profiles and release conditions.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use crate::constants::{DEFAULT_STICKY_HOLD_TIMEOUT_MS, DEFAULT_STICKY_WAIT_TIMEOUT_MS};
use crate::key_group::KeyGroup;

/// When the next non-ignored input action ends a waiting sticky key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub enum StickyOnKeyReleaseMode {
    /// Do not end on subsequent input actions (timeout, layer enter or exit, or cancel only).
    None,
    /// End before the next non-ignored input action executes.
    BeforePress,
    /// End after that press executes, while the consuming key is still held.
    AfterPress,
    /// End when the consuming input releases or before the next press, whichever comes first;
    /// unrelated releases do not end it.
    #[default]
    AfterRelease,
}

/// Release conditions after source release; the first match wins.
/// Waiting timeout, cancellation and hold behavior apply separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct StickyReleaseConditions {
    /// Whether and when the next non-ignored input action ends the sticky key.
    pub key: StickyOnKeyReleaseMode,
    /// End when any layer turns on.
    pub layer_enter: bool,
    /// End when the layer where the sticky key was activated turns off.
    pub layer_exit: bool,
}

/// Owned sticky profile used by host APIs and flash storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct StickyProfile {
    pub release_on: StickyReleaseConditions,
    /// Keys that neither consume the sticky key nor count as using it while held.
    pub ignore: KeyGroup,
    /// Milliseconds to wait after source release; `0` disables expiry.
    pub wait_timeout_ms: u16,
    /// Hold duration in milliseconds that ends the sticky on source release; `0` disables the check.
    pub hold_timeout_ms: u16,
    /// A `WM(key, modifiers)` sticky holds only the modifiers and taps the key on each press,
    /// instead of holding both and cancelling on the second press.
    pub repeat: bool,
}

impl StickyProfile {
    /// Whether a repeating sticky key would never end.
    pub fn repeats_forever(&self) -> bool {
        self.repeat
            && self.wait_timeout_ms == 0
            && self.release_on.key == StickyOnKeyReleaseMode::None
            && !self.release_on.layer_enter
            && !self.release_on.layer_exit
    }
}

impl Default for StickyProfile {
    fn default() -> Self {
        Self {
            release_on: StickyReleaseConditions::default(),
            ignore: KeyGroup::new(),
            wait_timeout_ms: DEFAULT_STICKY_WAIT_TIMEOUT_MS,
            hold_timeout_ms: DEFAULT_STICKY_HOLD_TIMEOUT_MS,
            repeat: false,
        }
    }
}

/// Default sticky profile index.
pub const STICKY_PROFILE_DEFAULT: u8 = u8::MAX;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_releases_after_next_release_only() {
        let cond = StickyReleaseConditions::default();
        assert_eq!(cond.key, StickyOnKeyReleaseMode::AfterRelease);
        assert!(!cond.layer_enter && !cond.layer_exit);
    }
}
