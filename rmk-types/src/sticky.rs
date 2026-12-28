//! Sticky key release conditions and defaults.

/// When the next non-ignored input action ends a waiting sticky key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum StickyOnKeyReleaseMode {
    /// Do not end on subsequent input actions (timeout, layer change, or cancel only).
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct StickyReleaseConditions {
    /// Whether and when the next non-ignored input action ends the sticky key.
    pub key: StickyOnKeyReleaseMode,
    /// End when the active layer differs from the layer where the sticky key was activated
    /// (observed on keyboard events and sticky deadlines).
    pub layer_change: bool,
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
        assert!(!cond.layer_change);
    }
}
