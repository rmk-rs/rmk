use core::num::NonZeroU8;

use rmk_types::action::KeyAction;
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::constants::MAX_COMBO_KEYS;

/// Runtime state for a single combo slot, paired by index with `CombosConfig::combos`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ComboState {
    sources: [Option<NonZeroU8>; MAX_COMBO_KEYS],
    /// Whether this combo has been triggered and is waiting for release.
    is_triggered: bool,
}

impl ComboState {
    /// Update the combo's state when a key is pressed.
    /// Returns true if the combo is updated.
    pub(crate) fn update(
        &mut self,
        config: &ComboConfig,
        key_action: &KeyAction,
        source: Option<NonZeroU8>,
        active_layer: u8,
    ) -> bool {
        if config.size() == 0 || self.is_triggered {
            // Ignore combo without actions
            return false;
        }

        if let Some(layer) = config.layer
            && layer != active_layer
        {
            return false;
        }

        if let (Some(i), Some(source)) = (config.find_key_action_index(key_action), source) {
            return *self.sources[i].get_or_insert(source) == source;
        }

        if !self.is_all_pressed(config) {
            self.reset();
        }
        false
    }

    pub(crate) fn member(&self, source: Option<NonZeroU8>) -> Option<usize> {
        let source = source?;
        self.sources.iter().position(|owner| *owner == Some(source))
    }

    /// Update the combo's state when a key is released.
    /// When the combo is fully released from triggered state, this function returns true.
    pub(crate) fn update_released(&mut self, member: usize) -> bool {
        self.sources[member] = None;

        self.sources.iter().all(Option::is_none) && core::mem::take(&mut self.is_triggered)
    }

    /// Mark the combo as done, if all actions are satisfied.
    pub(crate) fn trigger(&mut self, config: &ComboConfig) -> KeyAction {
        if self.is_triggered() {
            return config.output;
        }

        if self.is_all_pressed(config) {
            self.is_triggered = true;
        }
        config.output
    }

    /// Fully pressed but not fired yet.
    pub(crate) fn is_pending(&self, config: &ComboConfig) -> bool {
        self.is_all_pressed(config) && !self.is_triggered()
    }

    /// Check if the combo is dispatched into key event.
    pub(crate) fn is_triggered(&self) -> bool {
        self.is_triggered
    }

    /// Check if all keys of this combo are pressed, even if not yet dispatched.
    pub(crate) fn is_all_pressed(&self, config: &ComboConfig) -> bool {
        let cnt = config.size();
        cnt > 0 && self.sources[..cnt].iter().all(Option::is_some)
    }

    pub(crate) fn reset(&mut self) {
        self.sources = [None; MAX_COMBO_KEYS];
        self.is_triggered = false;
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::action::Action;
    use rmk_types::keycode::{HidKeyCode, KeyCode};

    use super::*;

    fn hid(k: HidKeyCode) -> KeyAction {
        KeyAction::Single(Action::Key(KeyCode::Hid(k)))
    }

    // A combo whose output is empty (`KC_NO`) must still mark itself triggered
    // once all its keys are pressed. `is_triggered` is what makes the release
    // path consume the combo keys' releases (see `process_combo`). Without it a
    // combo swallows the presses but forwards the releases, leaving a stateful
    // key such as a mouse wheel with an unpaired release that repeats forever.
    #[test]
    fn empty_output_combo_still_triggers_so_releases_are_consumed() {
        let config = ComboConfig::new([hid(HidKeyCode::A), hid(HidKeyCode::B)], KeyAction::No, None);
        let mut state = ComboState::default();
        let a = hid(HidKeyCode::A);
        let b = hid(HidKeyCode::B);

        assert!(state.update(&config, &a, NonZeroU8::new(1), 0));
        assert!(state.update(&config, &b, NonZeroU8::new(2), 0));
        assert!(state.is_all_pressed(&config));

        let output = state.trigger(&config);
        assert_eq!(output, KeyAction::No, "empty-output combo still emits nothing");
        assert!(
            state.is_triggered(),
            "a KC_NO combo must trigger so the release path consumes the releases"
        );
    }
}
