//! Behavior-config, sticky-profile and auto-mouse-layer handlers.

use rmk_types::auto_mouse_layer::AutoMouseLayer;
use rmk_types::protocol::rynk::command::{
    GetAutoMouseLayer, GetBehaviorConfig, GetKeyGroupPoolUsage, GetStickyProfile, SetAutoMouseLayer, SetBehaviorConfig,
    SetStickyProfile,
};
use rmk_types::protocol::rynk::{BehaviorConfig, RynkError, SetAutoMouseLayerRequest, SetStickyProfileRequest};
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
    async fn handle(&self, _: ()) -> Result<u16, RynkError> {
        Ok(self.ctx.keymap.key_group_pool_usage())
    }
}

impl Handle<GetAutoMouseLayer> for RynkService<'_> {
    async fn handle(&self, idx: u8) -> Result<AutoMouseLayer, RynkError> {
        self.ctx.get_auto_mouse_layer(idx).ok_or(RynkError::Invalid)
    }
}

impl Handle<SetAutoMouseLayer> for RynkService<'_> {
    async fn handle(&self, r: SetAutoMouseLayerRequest) -> Result<(), RynkError> {
        // The same limits `rmk-config` puts on `[[behavior.auto_mouse_layer]]`.
        let (_, _, num_layers) = self.ctx.keymap_dimensions();
        if r.config.target_layer as usize >= num_layers || r.config.timeout_ms == 0 || r.config.threshold == 0 {
            return Err(RynkError::Invalid);
        }
        match self.ctx.set_auto_mouse_layer(r.index, r.config).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RynkError::Invalid),
            Err(()) => Err(RynkError::StorageFault),
        }
    }
}
