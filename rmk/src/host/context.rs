//! Shared context for the Vial and Rynk host services.

use embassy_time::Duration;
use rmk_types::action::{EncoderAction, KeyAction};
use rmk_types::battery::BatteryStatus;
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::connection::{ConnectionStatus, ConnectionType};
use rmk_types::fork::Fork;
#[cfg(feature = "vial")]
use rmk_types::key_group::BuiltinKeyGroup;
#[cfg(feature = "rynk")]
use rmk_types::key_group::KeyGroup;
use rmk_types::led_indicator::LedIndicator;
use rmk_types::morse::{Morse, MorseProfile};
#[cfg(feature = "rynk")]
use rmk_types::protocol::rynk::BehaviorConfig;

use crate::config::behavior::{AutoMouseLayer, Combo};
use crate::event::KeyboardEventSource;
use crate::keymap::KeyMap;
#[cfg(feature = "storage")]
use crate::storage::schema::StorageItem;
#[cfg(feature = "storage")]
use crate::storage::store;

/// Context shared between Vial and Rynk host services.
pub(crate) struct KeyboardContext<'a> {
    pub keymap: &'a KeyMap<'a>,
    pub(crate) layout_blob: &'static [u8],
}

impl<'a> KeyboardContext<'a> {
    pub fn new(keymap: &'a KeyMap<'a>) -> Self {
        Self {
            keymap,
            layout_blob: &[],
        }
    }

    pub fn get_action(&self, layer: u8, row: u8, col: u8) -> KeyAction {
        self.keymap
            .get_action_at(KeyboardEventSource::key_pos(col, row), layer as usize)
    }

    pub fn get_action_flat(&self, index: usize) -> KeyAction {
        self.keymap.get_action_by_flat_index(index)
    }

    /// `(rows, cols, num_layers)`.
    pub fn keymap_dimensions(&self) -> (usize, usize, usize) {
        self.keymap.get_keymap_config()
    }

    /// The opaque, compressed physical-layout blob served by `GetLayout`.
    pub fn layout_blob(&self) -> &'static [u8] {
        self.layout_blob
    }

    pub async fn set_action(&self, layer: u8, row: u8, col: u8, action: KeyAction) -> Result<(), ()> {
        self.keymap
            .set_action_at(KeyboardEventSource::key_pos(col, row), layer as usize, action);
        #[cfg(feature = "storage")]
        store(StorageItem::Keymap {
            layer,
            row,
            col,
            action,
        })
        .await?;
        Ok(())
    }

    pub fn get_encoder(&self, layer: u8, idx: u8) -> Option<EncoderAction> {
        self.keymap.get_encoder_action(layer as usize, idx as usize)
    }

    /// Number of encoders per layer.
    pub fn num_encoders(&self) -> usize {
        self.keymap.num_encoders()
    }

    /// Write one encoder direction and persist the updated pair.
    pub async fn set_encoder_direction(
        &self,
        layer: u8,
        idx: u8,
        clockwise: bool,
        action: KeyAction,
    ) -> Result<(), ()> {
        let updated = self
            .keymap
            .set_encoder_direction(layer as usize, idx as usize, clockwise, action);
        #[cfg(feature = "storage")]
        if let Some(encoder) = updated {
            store(StorageItem::Encoder {
                layer,
                idx,
                action: encoder,
            })
            .await?;
        }
        #[cfg(not(feature = "storage"))]
        let _ = updated;
        Ok(())
    }

    /// Write both encoder directions in one synchronous RAM update, then persist
    /// once.
    pub async fn set_encoder(&self, layer: u8, idx: u8, action: EncoderAction) -> Result<(), ()> {
        let written = self.keymap.set_encoder(layer as usize, idx as usize, action);
        #[cfg(feature = "storage")]
        if written {
            store(StorageItem::Encoder { layer, idx, action }).await?;
        }
        #[cfg(not(feature = "storage"))]
        let _ = written;
        Ok(())
    }

    pub fn with_combos<R>(&self, f: impl FnOnce(&[Option<Combo>]) -> R) -> R {
        self.keymap.with_combos(|combos| f(combos))
    }

    /// Replace the combo at `idx` with `config` (or remove it if `config` is
    /// empty) and persist. No-op if `idx` is out of range.
    /// `Ok(false)` when `idx` is out of range (no slot written).
    pub async fn set_combo(&self, idx: u8, config: ComboConfig) -> Result<bool, ()> {
        let combo = if config.actions.is_empty() && config.output == KeyAction::No {
            None
        } else {
            Some(Combo::new(config.clone()))
        };
        if !self.keymap.set_combo(idx as usize, combo) {
            return Ok(false);
        }
        #[cfg(feature = "storage")]
        store(StorageItem::Combo { idx, config }).await?;
        #[cfg(not(feature = "storage"))]
        let _ = config;
        Ok(true)
    }

    pub fn get_morse(&self, idx: u8) -> Option<Morse> {
        self.keymap.get_morse(idx as usize).map(|morse| morse.clone())
    }

    pub fn morses_len(&self) -> usize {
        self.keymap.morses_len()
    }

    /// Mutate the morse at `idx` and persist. No-op if `idx` is out of range.
    pub async fn update_morse(&self, idx: u8, f: impl FnOnce(&mut Morse)) -> Result<(), ()> {
        #[cfg(feature = "storage")]
        {
            let updated = self.keymap.with_morse_mut(idx as usize, |morse| {
                f(morse);
                morse.clone()
            });
            if let Some(morse) = updated {
                store(StorageItem::Morse { idx, morse }).await?;
            }
        }
        #[cfg(not(feature = "storage"))]
        {
            self.keymap.with_morse_mut(idx as usize, f);
        }
        Ok(())
    }

    pub fn get_auto_mouse_layer(&self, idx: u8) -> Option<AutoMouseLayer> {
        self.keymap.get_auto_mouse_layer(idx as usize)
    }

    /// Replace auto-mouse layer `idx` and persist.
    /// Returns `Ok(false)` when `idx` is out of range or the key group pool is full.
    pub async fn set_auto_mouse_layer(&self, idx: u8, config: AutoMouseLayer) -> Result<bool, ()> {
        if !self.keymap.set_auto_mouse_layer(idx as usize, &config) {
            return Ok(false);
        }
        #[cfg(feature = "storage")]
        store(StorageItem::AutoMouseLayer { idx, config }).await?;
        #[cfg(not(feature = "storage"))]
        let _ = config;
        Ok(true)
    }

    pub fn combo_timeout(&self) -> Duration {
        self.keymap.combo_timeout()
    }

    pub fn one_shot_timeout(&self) -> Duration {
        self.keymap.one_shot_timeout()
    }

    pub fn tap_interval(&self) -> u16 {
        self.keymap.tap_interval()
    }

    pub fn tap_capslock_interval(&self) -> u16 {
        self.keymap.tap_capslock_interval()
    }

    pub fn morse_default_profile(&self) -> MorseProfile {
        self.keymap.morse_default_profile()
    }

    pub fn morse_prior_idle_time(&self) -> Duration {
        self.keymap.morse_prior_idle_time()
    }

    pub fn auto_shift_config(&self) -> crate::config::AutoShiftConfig {
        self.keymap.auto_shift_config()
    }

    #[cfg(feature = "rynk")]
    pub fn auto_shift_keys(&self) -> KeyGroup {
        self.keymap.auto_shift_keys()
    }

    #[cfg(feature = "vial")]
    pub fn auto_shift_builtin(&self) -> BuiltinKeyGroup {
        self.keymap.auto_shift_builtin()
    }

    pub async fn set_combo_timeout(&self, ms: u16) -> Result<(), ()> {
        self.keymap.set_combo_timeout(Duration::from_millis(ms as u64));
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(self.keymap.behavior_snapshot())).await?;
        Ok(())
    }

    pub async fn set_one_shot_timeout(&self, ms: u16) -> Result<(), ()> {
        self.keymap.set_one_shot_timeout(Duration::from_millis(ms as u64));
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(self.keymap.behavior_snapshot())).await?;
        Ok(())
    }

    pub async fn set_tap_interval(&self, ms: u16) -> Result<(), ()> {
        self.keymap.set_tap_interval(ms);
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(self.keymap.behavior_snapshot())).await?;
        Ok(())
    }

    pub async fn set_tap_capslock_interval(&self, ms: u16) -> Result<(), ()> {
        self.keymap.set_tap_capslock_interval(ms);
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(self.keymap.behavior_snapshot())).await?;
        Ok(())
    }

    pub async fn set_morse_default_profile(&self, profile: MorseProfile) -> Result<(), ()> {
        self.keymap.set_morse_default_profile(profile);
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(self.keymap.behavior_snapshot())).await?;
        Ok(())
    }

    pub async fn set_morse_prior_idle_time(&self, ms: u16) -> Result<(), ()> {
        self.keymap.set_morse_prior_idle_time(Duration::from_millis(ms as u64));
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(self.keymap.behavior_snapshot())).await?;
        Ok(())
    }

    #[cfg(feature = "vial")]
    pub async fn set_auto_shift_vial(
        &self,
        cfg: crate::config::AutoShiftConfig,
        builtin: BuiltinKeyGroup,
    ) -> Result<(), ()> {
        self.keymap.set_auto_shift_vial(cfg, builtin);
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(self.keymap.behavior_snapshot())).await?;
        Ok(())
    }

    /// Apply all global behavior settings and persist.
    /// Returns `Ok(false)` when validation fails or the key group pool is full (leaving RAM unchanged).
    #[cfg(feature = "rynk")]
    pub async fn set_behavior_config(&self, cfg: BehaviorConfig) -> Result<bool, ()> {
        let BehaviorConfig {
            combo_timeout_ms,
            oneshot_timeout_ms,
            tap_interval_ms,
            tap_capslock_interval_ms,
            morse_default_profile,
            morse_prior_idle_time_ms,
            auto_shift_enabled,
            auto_shift_timeout_ms,
            auto_shift_modifiers,
            auto_shift_repeat,
            auto_shift_no_auto_repeat,
            auto_shift_keys,
        } = cfg;
        if auto_shift_timeout_ms == 0 {
            return Ok(false);
        }
        let mut auto_shift = self.keymap.auto_shift_config();
        auto_shift.enabled = auto_shift_enabled;
        auto_shift.timeout_ms = auto_shift_timeout_ms;
        auto_shift.modifiers = auto_shift_modifiers;
        auto_shift.repeat = auto_shift_repeat;
        auto_shift.no_auto_repeat = auto_shift_no_auto_repeat;
        if !self.keymap.set_auto_shift(auto_shift, &auto_shift_keys) {
            return Ok(false);
        }
        self.keymap
            .set_combo_timeout(Duration::from_millis(combo_timeout_ms as u64));
        self.keymap
            .set_one_shot_timeout(Duration::from_millis(oneshot_timeout_ms as u64));
        self.keymap.set_tap_interval(tap_interval_ms);
        self.keymap.set_tap_capslock_interval(tap_capslock_interval_ms);
        self.keymap.set_morse_default_profile(morse_default_profile);
        self.keymap
            .set_morse_prior_idle_time(Duration::from_millis(morse_prior_idle_time_ms as u64));
        #[cfg(feature = "storage")]
        store(StorageItem::BehaviorConfig(crate::storage::schema::BehaviorConfig {
            prior_idle_time: morse_prior_idle_time_ms,
            morse_default_profile,
            combo_timeout: combo_timeout_ms,
            one_shot_timeout: oneshot_timeout_ms,
            tap_interval: tap_interval_ms,
            tap_capslock_interval: tap_capslock_interval_ms,
            auto_shift_enabled,
            auto_shift_timeout: auto_shift_timeout_ms,
            auto_shift_modifiers,
            auto_shift_repeat,
            auto_shift_no_auto_repeat,
            auto_shift_keys,
        }))
        .await?;
        Ok(true)
    }

    pub async fn set_layout_options(&self, opts: u32) -> Result<(), ()> {
        self.keymap.set_layout_option(opts);
        #[cfg(feature = "storage")]
        store(StorageItem::LayoutOption(opts)).await?;
        Ok(())
    }

    pub fn layout_options(&self) -> u32 {
        self.keymap.layout_option()
    }

    pub async fn reset_storage(&self) {
        #[cfg(feature = "storage")]
        crate::storage::reset().await;
    }

    pub fn led_indicator(&self) -> LedIndicator {
        crate::state::current_led_indicator()
    }

    pub fn connection_status(&self) -> ConnectionStatus {
        crate::state::current_connection_status()
    }

    pub fn battery_status(&self) -> BatteryStatus {
        crate::input_device::battery::current_battery_status()
    }

    pub fn active_layer(&self) -> u8 {
        self.keymap.active_layer()
    }

    pub fn default_layer(&self) -> u8 {
        self.keymap.get_default_layer()
    }

    pub async fn set_default_layer(&self, layer: u8) -> Result<(), ()> {
        self.keymap.set_default_layer(layer);
        #[cfg(feature = "storage")]
        store(StorageItem::DefaultLayer(layer)).await?;
        Ok(())
    }

    /// Tiebreaker connection currently chosen as preferred — independent
    /// of which transport is actively routable.
    pub fn preferred_connection(&self) -> ConnectionType {
        crate::state::current_connection_status().preferred
    }

    pub fn get_fork(&self, idx: u8) -> Option<Fork> {
        self.keymap.with_forks(|forks| forks.get(idx as usize).copied())
    }

    /// Replace the fork at `idx` with `fork` and persist.
    /// `Ok(false)` when `idx` is out of range (no slot written).
    pub async fn set_fork(&self, idx: u8, fork: Fork) -> Result<bool, ()> {
        let valid = self.keymap.with_forks_mut(|forks| {
            if let Some(slot) = forks.get_mut(idx as usize) {
                *slot = fork;
                true
            } else {
                false
            }
        });
        #[cfg(feature = "storage")]
        if valid {
            store(StorageItem::Fork { idx, fork }).await?;
        }
        Ok(valid)
    }

    #[cfg(feature = "host_lock")]
    pub fn read_matrix_state(&self, target: &mut [u8]) {
        self.keymap.read_matrix_state(target);
    }
}
