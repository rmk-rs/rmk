//! Behavior-config and sticky-profile handlers.

use rmk_types::key_group::KeyGroupPoolUsage;
use rmk_types::protocol::rynk::command::{
    GetBehaviorConfig, GetKeyGroupPoolUsage, GetStickyProfile, SetBehaviorConfig, SetStickyProfile,
};
use rmk_types::protocol::rynk::{BehaviorConfig, RynkError, SetStickyProfileRequest};
use rmk_types::sticky::StickyProfile;

use super::super::RynkService;
use super::Handle;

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

impl Handle<GetStickyProfile> for RynkService<'_> {
    async fn handle(&self, idx: u8) -> Result<StickyProfile, RynkError> {
        self.ctx.get_sticky_profile(idx).ok_or(RynkError::Invalid)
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
    async fn handle(&self, _: ()) -> Result<KeyGroupPoolUsage, RynkError> {
        Ok(self.ctx.keymap.key_group_pool_usage())
    }
}
