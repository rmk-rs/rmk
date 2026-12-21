//! Sticky key release conditions and defaults.

use bitfield_struct::bitfield;

/// When the next non-ignored input action ends a waiting sticky key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[repr(u8)]
pub enum StickyNextKeyRelease {
    /// Do not end on subsequent input actions (timeout, layer change, or cancel only).
    None = 0,
    /// End before the next non-ignored input action executes.
    BeforePress = 1,
    /// End after that press executes, while the consuming key is still held.
    AfterPress = 2,
    /// End when the consuming input releases; unrelated releases do not end it.
    #[default]
    AfterRelease = 3,
}

impl StickyNextKeyRelease {
    const fn into_bits(self) -> u8 {
        self as u8
    }

    const fn from_bits(value: u8) -> Self {
        match value {
            1 => Self::BeforePress,
            2 => Self::AfterPress,
            3 => Self::AfterRelease,
            _ => Self::None,
        }
    }
}

/// Release conditions after source release; the first match wins.
/// Waiting timeout, cancellation and hold behavior apply separately.
#[bitfield(u8, order = Lsb, default = false, defmt = cfg(feature = "defmt"))]
#[derive(PartialEq, Eq)]
pub struct StickyReleaseConditions {
    /// Whether and when the next non-ignored input action ends the sticky key.
    #[bits(2)]
    pub next_key: StickyNextKeyRelease,
    /// End when a layer becomes active (observed on keyboard events and sticky deadlines).
    #[bits(1)]
    pub layer_enter: bool,
    /// End when a layer becomes inactive (observed on keyboard events and sticky deadlines).
    #[bits(1)]
    pub layer_exit: bool,
    #[bits(4)]
    _reserved: u8,
}

impl Default for StickyReleaseConditions {
    fn default() -> Self {
        Self::new().with_next_key(StickyNextKeyRelease::AfterRelease)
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
        assert_eq!(cond.next_key(), StickyNextKeyRelease::AfterRelease);
        assert!(!cond.layer_enter());
        assert!(!cond.layer_exit());
    }

    #[test]
    fn next_key_and_layer_bits_round_trip_independently() {
        for next_key in [
            StickyNextKeyRelease::None,
            StickyNextKeyRelease::BeforePress,
            StickyNextKeyRelease::AfterPress,
            StickyNextKeyRelease::AfterRelease,
        ] {
            let cond = StickyReleaseConditions::new()
                .with_next_key(next_key)
                .with_layer_enter(true)
                .with_layer_exit(false);
            let round = StickyReleaseConditions::from_bits(cond.into_bits());
            assert_eq!(round.next_key(), next_key);
            assert!(round.layer_enter());
            assert!(!round.layer_exit());
        }
    }
}
