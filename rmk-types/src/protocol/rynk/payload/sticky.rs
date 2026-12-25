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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Action;
    use crate::constants::KEY_GROUP_ITEMS;
    use crate::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
    use crate::key_position::KeyPos;
    use crate::keycode::{ConsumerKey, HidKeyCode, KeyCode};
    use crate::protocol::rynk::tests::{assert_max_size_bound, round_trip};
    use crate::sticky::{STICKY_PROFILE_DEFAULT, StickyOnKeyReleaseMode, StickyReleaseConditions};

    #[test]
    fn round_trip_set_sticky_profile_request() {
        round_trip(&SetStickyProfileRequest {
            index: STICKY_PROFILE_DEFAULT,
            config: StickyProfile {
                release_on: StickyReleaseConditions::new()
                    .with_key(StickyOnKeyReleaseMode::BeforePress)
                    .with_layer_change(true),
                ignore: KeyGroup::from_array(
                    BuiltinKeyGroup::MODIFIER | BuiltinKeyGroup::LEFT_HAND,
                    [
                        KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab))),
                        KeyGroupItem::Pos(KeyPos { row: 1, col: 2 }),
                    ],
                ),
                wait_timeout_ms: 5000,
                hold_timeout_ms: 250,
            },
        });

        let mut full_ignore = KeyGroup::from_builtin(!BuiltinKeyGroup::EMPTY);
        for _ in 0..KEY_GROUP_ITEMS {
            full_ignore
                .keys
                .push(KeyGroupItem::Action(Action::Key(KeyCode::Consumer(
                    ConsumerKey::PlayPause,
                ))))
                .unwrap();
        }
        let max_req = SetStickyProfileRequest {
            index: u8::MAX,
            config: StickyProfile {
                release_on: StickyReleaseConditions::from_bits(0xFF),
                ignore: full_ignore,
                wait_timeout_ms: u16::MAX,
                hold_timeout_ms: u16::MAX,
            },
        };
        round_trip(&max_req);
        assert_max_size_bound(&max_req);
    }
}
