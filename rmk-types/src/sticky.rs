//! Sticky key release conditions, profiles, and defaults, shared by `SK`, `OSM` and `OSL`.

use bitfield_struct::bitfield;
use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use crate::constants::{DEFAULT_STICKY_HOLD_TIMEOUT_MS, DEFAULT_STICKY_WAIT_TIMEOUT_MS};
use crate::key_group::KeyGroup;

/// When the next non-ignored input action ends a waiting sticky key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
#[repr(u8)]
pub enum StickyOnKeyReleaseMode {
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

impl StickyOnKeyReleaseMode {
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
#[derive(MaxSize, PartialEq, Eq)]
pub struct StickyReleaseConditions {
    /// Whether and when the next non-ignored input action ends the sticky key.
    #[bits(2)]
    pub key: StickyOnKeyReleaseMode,
    /// End when the active layer differs from the layer where the sticky key was activated
    /// (observed on keyboard events and sticky deadlines).
    #[bits(1)]
    pub layer_change: bool,
    #[bits(5)]
    _reserved: u8,
}

impl Serialize for StickyReleaseConditions {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            #[derive(Serialize)]
            struct Repr {
                next_key: StickyNextKeyRelease,
                layer_enter: bool,
                layer_exit: bool,
            }
            Repr {
                next_key: self.next_key(),
                layer_enter: self.layer_enter(),
                layer_exit: self.layer_exit(),
            }
            .serialize(serializer)
        } else {
            self.into_bits().serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for StickyReleaseConditions {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            #[derive(Deserialize)]
            #[serde(default, deny_unknown_fields)]
            struct Repr {
                next_key: StickyNextKeyRelease,
                layer_enter: bool,
                layer_exit: bool,
            }
            impl Default for Repr {
                fn default() -> Self {
                    Self {
                        next_key: StickyNextKeyRelease::None,
                        layer_enter: false,
                        layer_exit: false,
                    }
                }
            }
            let r = Repr::deserialize(deserializer)?;
            Ok(Self::new()
                .with_next_key(r.next_key)
                .with_layer_enter(r.layer_enter)
                .with_layer_exit(r.layer_exit))
        } else {
            Ok(Self::from_bits(u8::deserialize(deserializer)?))
        }
    }
}

#[cfg(feature = "wasm")]
const _: () = {
    #[::wasm_bindgen::prelude::wasm_bindgen(typescript_custom_section)]
    const TS_APPEND_CONTENT: &'static str = "export type StickyReleaseConditions = { next_key: StickyNextKeyRelease; layer_enter: boolean; layer_exit: boolean; };";
};

crate::wasm_object_abi!(StickyReleaseConditions, "StickyReleaseConditions");

impl StickyReleaseConditions {
    /// Defined bit mask covering `next_key` (bits 0..2), `layer_enter` (bit 2), and `layer_exit` (bit 3).
    const DEFINED_MASK: u8 = 0x0F;

    /// Returns `true` when reserved bits are zero.
    pub const fn is_valid(self) -> bool {
        (self.into_bits() & !Self::DEFINED_MASK) == 0
    }
}

impl Default for StickyReleaseConditions {
    fn default() -> Self {
        Self::new().with_key(StickyOnKeyReleaseMode::AfterRelease)
    }
}

/// Owned sticky key profile used by host APIs, Rynk protocol, and flash storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct StickyProfile {
    /// Release conditions after source release; the first match wins.
    pub release_on: StickyReleaseConditions,
    /// Key group excluded from consumption and hold detection; presses restart the wait timer.
    pub ignore: KeyGroup,
    /// Milliseconds to wait after source release; `0` disables expiry.
    pub wait_timeout_ms: u16,
    /// Hold duration in milliseconds that ends the sticky on source release; `0` disables duration check.
    pub hold_timeout_ms: u16,
}

impl Default for StickyProfile {
    fn default() -> Self {
        Self {
            release_on: StickyReleaseConditions::default(),
            ignore: KeyGroup::new(),
            wait_timeout_ms: DEFAULT_STICKY_WAIT_TIMEOUT_MS,
            hold_timeout_ms: DEFAULT_STICKY_HOLD_TIMEOUT_MS,
        }
    }
}

/// Default profile index shared by `SK`, `OSM` and `OSL`.
pub const STICKY_PROFILE_DEFAULT: u8 = u8::MAX;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Action;
    use crate::key_group::{BuiltinKeyGroup, KeyGroupItem};
    use crate::key_position::KeyPos;
    use crate::keycode::{HidKeyCode, KeyCode};

    #[test]
    fn default_releases_after_next_release_only() {
        let cond = StickyReleaseConditions::default();
        assert_eq!(cond.key(), StickyOnKeyReleaseMode::AfterRelease);
        assert!(!cond.layer_change());
    }

    #[test]
    fn key_and_layer_bits_round_trip_independently() {
        for layer_change in [false, true] {
            for key in [
                StickyOnKeyReleaseMode::None,
                StickyOnKeyReleaseMode::BeforePress,
                StickyOnKeyReleaseMode::AfterPress,
                StickyOnKeyReleaseMode::AfterRelease,
            ] {
                let cond = StickyReleaseConditions::new()
                    .with_key(key)
                    .with_layer_change(layer_change);
                let round = StickyReleaseConditions::from_bits(cond.into_bits());
                assert_eq!(round.key(), key);
                assert_eq!(round.layer_change(), layer_change);
                assert!(round.is_valid());
            }
        }
        assert!(!StickyReleaseConditions::from_bits(0x10).is_valid());
    }

    #[test]
    fn sticky_profile_postcard_round_trip() {
        let profile = StickyProfile {
            release_on: StickyReleaseConditions::new()
                .with_next_key(StickyNextKeyRelease::BeforePress)
                .with_layer_exit(true),
            ignore: KeyGroup::from_array(
                BuiltinKeyGroup::MODIFIER | BuiltinKeyGroup::LEFT_HAND,
                [
                    KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab))),
                    KeyGroupItem::Pos(KeyPos { row: 1, col: 2 }),
                ],
            ),
            wait_timeout_ms: 5000,
            hold_timeout_ms: 0,
        };
        let mut buf = [0u8; StickyProfile::POSTCARD_MAX_SIZE];
        let encoded = postcard::to_slice(&profile, &mut buf).unwrap();
        let decoded: StickyProfile = postcard::from_bytes(encoded).unwrap();
        assert_eq!(decoded, profile);
    }
}
