//! Shared context for the Vial and Rynk host services.

#[cfg(feature = "storage")]
use core::pin::Pin;
#[cfg(feature = "storage")]
use core::task::Context;
use core::task::Poll;

use embassy_time::Duration;
use rmk_types::action::{EncoderAction, KeyAction};
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::fork::Fork;
use rmk_types::morse::{Morse, MorseProfile};
#[cfg(feature = "rynk")]
use rmk_types::protocol::rynk::BehaviorConfig;
#[cfg(all(feature = "vial", feature = "storage"))]
use rmk_types::sticky::STICKY_PROFILE_DEFAULT;
#[cfg(feature = "rynk")]
use rmk_types::sticky::StickyProfile;

use crate::config::behavior::{AutoMouseLayer, Combo};
use crate::event::KeyboardEventSource;
use crate::keymap::KeyMap;
#[cfg(feature = "storage")]
use crate::storage::schema::StorageKey;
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

    pub fn set_action(
        &self,
        layer: u8,
        row: u8,
        col: u8,
        action: KeyAction,
    ) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap
            .set_action_at(KeyboardEventSource::key_pos(col, row), layer as usize, action);
        #[cfg(feature = "storage")]
        return store(StorageKey::keymap(layer, row, col), &action);
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(()))
    }

    pub fn get_encoder(&self, layer: u8, idx: u8) -> Option<EncoderAction> {
        self.keymap.get_encoder_action(layer as usize, idx as usize)
    }

    /// Number of encoders per layer.
    pub fn num_encoders(&self) -> usize {
        self.keymap.num_encoders()
    }

    /// Write one encoder direction and persist the updated pair.
    pub fn set_encoder_direction(
        &self,
        layer: u8,
        idx: u8,
        clockwise: bool,
        action: KeyAction,
    ) -> impl Future<Output = Result<(), ()>> + use<> {
        let updated = self
            .keymap
            .set_encoder_direction(layer as usize, idx as usize, clockwise, action);
        #[cfg(feature = "storage")]
        return OptionalWrite(updated.map(|encoder| store(StorageKey::encoder(layer, idx), &encoder)));
        #[cfg(not(feature = "storage"))]
        {
            let _ = updated;
            ready_now(Ok(()))
        }
    }

    /// Write both encoder directions in one synchronous RAM update, then persist
    /// once.
    pub fn set_encoder(
        &self,
        layer: u8,
        idx: u8,
        action: EncoderAction,
    ) -> impl Future<Output = Result<(), ()>> + use<> {
        let written = self.keymap.set_encoder(layer as usize, idx as usize, action);
        #[cfg(feature = "storage")]
        return OptionalWrite(written.then(|| store(StorageKey::encoder(layer, idx), &action)));
        #[cfg(not(feature = "storage"))]
        {
            let _ = written;
            ready_now(Ok(()))
        }
    }

    pub fn with_combos<R>(&self, f: impl FnOnce(&[Option<Combo>]) -> R) -> R {
        self.keymap.with_combos(|combos| f(combos))
    }

    /// Replace the combo at `idx` with `config` (or remove it if `config` is
    /// empty) and persist. No-op if `idx` is out of range.
    /// `Ok(false)` when `idx` is out of range (no slot written).
    pub fn set_combo(&self, idx: u8, config: ComboConfig) -> impl Future<Output = Result<bool, ()>> + use<> {
        let in_range = (idx as usize) < crate::MAX_COMBOS;
        #[cfg(feature = "storage")]
        let write = in_range.then(|| store(StorageKey::combo(idx), &config));
        if in_range {
            let combo = if config.actions.is_empty() && config.output == KeyAction::No {
                None
            } else {
                Some(Combo::new(config))
            };
            self.keymap.set_combo(idx as usize, combo);
        }
        #[cfg(feature = "storage")]
        return WrittenWrite(write);
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(in_range))
    }

    pub fn get_morse(&self, idx: u8) -> Option<Morse> {
        self.keymap.get_morse(idx as usize).map(|morse| morse.clone())
    }

    pub fn morses_len(&self) -> usize {
        self.keymap.morses_len()
    }

    /// Mutate the morse at `idx` and persist. No-op if `idx` is out of range.
    pub fn update_morse<F: FnOnce(&mut Morse)>(&self, idx: u8, f: F) -> impl Future<Output = Result<(), ()>> + use<F> {
        #[cfg(feature = "storage")]
        return OptionalWrite(self.keymap.with_morse_mut(idx as usize, |morse| {
            f(morse);
            store(StorageKey::morse(idx), morse)
        }));
        #[cfg(not(feature = "storage"))]
        {
            self.keymap.with_morse_mut(idx as usize, f);
            ready_now(Ok(()))
        }
    }

    pub fn get_auto_mouse_layer(&self, idx: u8) -> Option<AutoMouseLayer> {
        self.keymap.get_auto_mouse_layer(idx as usize)
    }

    /// Replace auto-mouse layer `idx` and persist.
    /// Returns `Ok(false)` when `idx` is out of range or the key group pool is full.
    pub fn set_auto_mouse_layer(
        &self,
        idx: u8,
        config: AutoMouseLayer,
    ) -> impl Future<Output = Result<bool, ()>> + use<> {
        let written = self.keymap.set_auto_mouse_layer(idx as usize, &config);
        #[cfg(feature = "storage")]
        return WrittenWrite(written.then(|| store(StorageKey::auto_mouse_layer(idx), &config)));
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(written))
    }

    #[cfg(feature = "rynk")]
    pub fn get_sticky_profile(&self, idx: u8) -> Option<StickyProfile> {
        self.keymap.get_sticky_profile(idx)
    }

    /// Replace sticky profile `idx` (`STICKY_PROFILE_DEFAULT` for the default one) and persist.
    /// Returns `Ok(false)` when `idx` is out of range or the key group pool is full.
    #[cfg(feature = "rynk")]
    pub fn set_sticky_profile(
        &self,
        idx: u8,
        profile: StickyProfile,
    ) -> impl Future<Output = Result<bool, ()>> + use<> {
        let written = self.keymap.set_sticky_profile(idx, &profile);
        #[cfg(feature = "storage")]
        return WrittenWrite(written.then(|| store(StorageKey::sticky_profile(idx), &profile)));
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(written))
    }

    pub fn combo_timeout(&self) -> Duration {
        self.keymap.combo_timeout()
    }

    #[cfg(feature = "vial")]
    pub fn one_shot_timeout(&self) -> u16 {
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

    fn store_behavior(&self) -> impl Future<Output = Result<(), ()>> + use<> {
        #[cfg(feature = "storage")]
        return store(StorageKey::behavior_config(), &self.keymap.behavior_snapshot());
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(()))
    }

    pub fn set_combo_timeout(&self, ms: u16) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_combo_timeout(Duration::from_millis(ms as u64));
        self.store_behavior()
    }

    #[cfg(feature = "vial")]
    pub fn set_one_shot_timeout(&self, ms: u16) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_one_shot_timeout(ms);
        #[cfg(feature = "storage")]
        {
            let cfg = self.keymap.sticky_profile(STICKY_PROFILE_DEFAULT);
            let profile = cfg.to_sticky_profile(cfg.ignore.cloned().unwrap_or_default());
            store(StorageKey::sticky_profile(STICKY_PROFILE_DEFAULT), &profile)
        }
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(()))
    }

    pub fn set_tap_interval(&self, ms: u16) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_tap_interval(ms);
        self.store_behavior()
    }

    pub fn set_tap_capslock_interval(&self, ms: u16) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_tap_capslock_interval(ms);
        self.store_behavior()
    }

    pub fn set_morse_default_profile(&self, profile: MorseProfile) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_morse_default_profile(profile);
        self.store_behavior()
    }

    pub fn set_morse_prior_idle_time(&self, ms: u16) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_morse_prior_idle_time(Duration::from_millis(ms as u64));
        self.store_behavior()
    }

    #[cfg(feature = "rynk")]
    pub fn set_behavior_config(&self, cfg: BehaviorConfig) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap
            .set_combo_timeout(Duration::from_millis(cfg.combo_timeout_ms as u64));
        self.keymap.set_tap_interval(cfg.tap_interval_ms);
        self.keymap.set_tap_capslock_interval(cfg.tap_capslock_interval_ms);
        self.keymap.set_morse_default_profile(cfg.morse_default_profile);
        self.keymap
            .set_morse_prior_idle_time(Duration::from_millis(cfg.morse_prior_idle_time_ms as u64));
        self.store_behavior()
    }

    pub fn set_layout_options(&self, opts: u32) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_layout_option(opts);
        #[cfg(feature = "storage")]
        return store(StorageKey::layout_option(), &opts);
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(()))
    }

    pub fn layout_options(&self) -> u32 {
        self.keymap.layout_option()
    }

    pub fn reset_storage(&self) -> impl Future<Output = ()> + use<> {
        #[cfg(feature = "storage")]
        return crate::storage::reset();
        #[cfg(not(feature = "storage"))]
        ready_now(())
    }

    pub fn active_layer(&self) -> u8 {
        self.keymap.active_layer()
    }

    pub fn default_layer(&self) -> u8 {
        self.keymap.get_default_layer()
    }

    pub fn set_default_layer(&self, layer: u8) -> impl Future<Output = Result<(), ()>> + use<> {
        self.keymap.set_default_layer(layer);
        #[cfg(feature = "storage")]
        return store(StorageKey::default_layer(), &layer);
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(()))
    }

    pub fn get_fork(&self, idx: u8) -> Option<Fork> {
        self.keymap.with_forks(|forks| forks.get(idx as usize).copied())
    }

    /// Replace the fork at `idx` with `fork` and persist.
    /// `Ok(false)` when `idx` is out of range (no slot written).
    pub fn set_fork(&self, idx: u8, fork: Fork) -> impl Future<Output = Result<bool, ()>> + use<> {
        let written = self.keymap.set_fork(idx as usize, fork);
        #[cfg(feature = "storage")]
        return WrittenWrite(written.then(|| store(StorageKey::fork(idx), &fork)));
        #[cfg(not(feature = "storage"))]
        ready_now(Ok(written))
    }

    #[cfg(feature = "host_lock")]
    pub fn read_matrix_state(&self, target: &mut [u8]) {
        self.keymap.read_matrix_state(target);
    }
}

#[cfg(feature = "storage")]
struct OptionalWrite<F>(Option<F>);

#[cfg(feature = "storage")]
impl<F: Future<Output = Result<(), ()>>> Future for OptionalWrite<F> {
    type Output = Result<(), ()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `self.0` is structurally pinned (`OptionalWrite` has no `Drop` or manual `Unpin`).
        match unsafe { self.map_unchecked_mut(|s| &mut s.0) }.as_pin_mut() {
            Some(write) => write.poll(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

#[cfg(feature = "storage")]
struct WrittenWrite<F>(Option<F>);

#[cfg(feature = "storage")]
impl<F: Future<Output = Result<(), ()>>> Future for WrittenWrite<F> {
    type Output = Result<bool, ()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `self.0` is structurally pinned (`WrittenWrite` has no `Drop` or manual `Unpin`).
        match unsafe { self.map_unchecked_mut(|s| &mut s.0) }.as_pin_mut() {
            Some(write) => write.poll(cx).map(|r| r.map(|()| true)),
            None => Poll::Ready(Ok(false)),
        }
    }
}

#[cfg(not(feature = "storage"))]
fn ready_now<T: Copy>(value: T) -> impl Future<Output = T> {
    core::future::poll_fn(move |_| Poll::Ready(value))
}
