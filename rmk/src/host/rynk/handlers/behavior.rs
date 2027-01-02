//! Behavior-config and sticky-profile handlers.

use rmk_types::key_group::{BuiltinKeyGroup, KeyGroupItem};
use rmk_types::protocol::rynk::command::{
    GetBehaviorConfig, GetKeyGroupPoolUsage, GetStickyProfile, SetBehaviorConfig, SetStickyProfile,
};
use rmk_types::protocol::rynk::{BehaviorConfig, RynkError, RynkMessage, SetStickyProfileRequest};
use rmk_types::sticky::StickyReleaseConditions;
use serde::Serialize;

use super::super::RynkService;
use super::{Handle, HandleBulk};

/// Borrowed wire-equivalent of [`rmk_types::key_group::KeyGroup`].
#[derive(Serialize)]
struct KeyGroupRef<'a> {
    builtin: BuiltinKeyGroup,
    keys: &'a [KeyGroupItem],
}

/// Borrowed wire-equivalent of [`rmk_types::sticky::StickyProfile`] so
/// `GetStickyProfile` encodes straight from the key-group pool without
/// materializing a `heapless::Vec<KeyGroupItem, KEY_GROUP_ITEMS>` on the stack.
#[derive(Serialize)]
struct StickyProfileRef<'a> {
    release_on: StickyReleaseConditions,
    ignore: KeyGroupRef<'a>,
    wait_timeout_ms: u16,
    hold_timeout_ms: u16,
}

impl Handle<GetBehaviorConfig> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<BehaviorConfig, RynkError> {
        Ok(BehaviorConfig {
            combo_timeout_ms: self.ctx.combo_timeout().as_millis() as u16,
            tap_interval_ms: self.ctx.tap_interval(),
            tap_capslock_interval_ms: self.ctx.tap_capslock_interval(),
            morse_default_profile: self.ctx.morse_default_profile(),
            morse_prior_idle_time_ms: self.ctx.morse_prior_idle_time().as_millis() as u16,
        })
    }
}

impl Handle<SetBehaviorConfig> for RynkService<'_> {
    async fn handle(&self, cfg: BehaviorConfig) -> Result<(), RynkError> {
        self.ctx.set_behavior_config(cfg).await.or(Err(RynkError::StorageFault))
    }
}

impl HandleBulk<GetStickyProfile> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let idx = msg.decode_request::<u8>()?;
        self.ctx
            .with_sticky_profile(idx, |profile, builtin, keys| {
                msg.encode_response(&StickyProfileRef {
                    release_on: profile.release_on,
                    ignore: KeyGroupRef { builtin, keys },
                    wait_timeout_ms: profile.wait_timeout_ms,
                    hold_timeout_ms: profile.hold_timeout_ms,
                })
            })
            .ok_or(RynkError::Invalid)?
    }
}

impl Handle<SetStickyProfile> for RynkService<'_> {
    async fn handle(&self, r: SetStickyProfileRequest) -> Result<(), RynkError> {
        match self.ctx.set_sticky_profile(r.index, r.config).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RynkError::Invalid),
            Err(()) => Err(RynkError::StorageFault),
        }
    }
}

impl Handle<GetKeyGroupPoolUsage> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<u16, RynkError> {
        Ok(self.ctx.keymap.key_group_pool_usage())
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::action::Action;
    use rmk_types::key_group::KeyGroup;
    use rmk_types::key_position::KeyPos;
    use rmk_types::keycode::{HidKeyCode, KeyCode};
    use rmk_types::sticky::{StickyOnKeyReleaseMode, StickyProfile};

    use super::*;

    #[test]
    fn sticky_profile_ref_matches_sticky_profile_wire_bytes() {
        let samples = [
            StickyProfile::default(),
            StickyProfile {
                release_on: StickyReleaseConditions {
                    key: StickyOnKeyReleaseMode::BeforePress,
                    layer_change: true,
                },
                ignore: KeyGroup::from_array(
                    BuiltinKeyGroup::MODIFIER | BuiltinKeyGroup::LEFT_HAND,
                    [
                        KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab))),
                        KeyGroupItem::Pos(KeyPos { row: 1, col: 2 }),
                    ],
                ),
                wait_timeout_ms: 1500,
                hold_timeout_ms: 250,
            },
        ];
        for owned in samples {
            let borrowed = StickyProfileRef {
                release_on: owned.release_on,
                ignore: KeyGroupRef {
                    builtin: owned.ignore.builtin,
                    keys: &owned.ignore.keys,
                },
                wait_timeout_ms: owned.wait_timeout_ms,
                hold_timeout_ms: owned.hold_timeout_ms,
            };
            let mut a = [0u8; 128];
            let mut b = [0u8; 128];
            let enc_a = postcard::to_slice(&owned, &mut a).unwrap();
            let enc_b = postcard::to_slice(&borrowed, &mut b).unwrap();
            assert_eq!(enc_a, enc_b);
        }
    }
}
