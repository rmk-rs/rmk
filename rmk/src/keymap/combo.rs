use rmk_types::action::KeyAction;
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::constants::MAX_COMBO_KEYS;

use crate::event::{KeyboardEvent, KeyboardEventSource};

// ComboState.captured is a u16 bitmask, so combos are limited to 16 keys.
// Use core::assert! explicitly — the crate-level `assert!` macro dispatches to
// defmt::assert! which is not const-compatible.
const _: () = core::assert!(
    MAX_COMBO_KEYS <= 16,
    "MAX_COMBO_KEYS exceeds 16 — ComboState.captured is u16 and cannot track more than 16 keys"
);

/// Runtime state for a single combo slot, paired by index with `CombosConfig::combos`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ComboState {
    /// Members whose presses were captured and have not been released yet.
    captured: u16,
    /// New presses sent to the keymap, indexed by combo member.
    repressed: [Option<KeyboardEventSource>; MAX_COMBO_KEYS],
    /// Whether this combo has been triggered and is waiting for release.
    is_triggered: bool,
}

pub(crate) struct ComboRelease {
    pub(crate) consume_key: bool,
    pub(crate) release_output: bool,
}

impl ComboState {
    /// Update the combo's state when a key is pressed.
    /// Returns true if the combo is updated.
    pub(crate) fn update(
        &mut self,
        config: &ComboConfig,
        key_action: &KeyAction,
        key_event: KeyboardEvent,
        active_layer: u8,
    ) -> bool {
        if !key_event.pressed || config.size() == 0 || self.is_triggered {
            // Ignore combo without actions
            return false;
        }

        if let Some(layer) = config.layer
            && layer != active_layer
        {
            return false;
        }

        let action_idx = config.find_key_action_index(key_action);
        if let Some(i) = action_idx {
            self.captured |= 1 << i;
        } else if !self.is_all_pressed(config) {
            self.reset();
        }
        action_idx.is_some()
    }

    pub(crate) fn member_is_pressed(&self, member: usize) -> bool {
        self.captured & (1 << member) != 0 || self.repressed[member].is_some()
    }

    pub(crate) fn repress(&mut self, member: usize, source: KeyboardEventSource) {
        self.repressed[member] = Some(source);
    }

    pub(crate) fn repressed_member(&self, source: KeyboardEventSource) -> Option<usize> {
        self.repressed.iter().position(|pressed| *pressed == Some(source))
    }

    /// Match the release by source when no fallback action was supplied.
    pub(crate) fn update_released(
        &mut self,
        config: &ComboConfig,
        fallback_action: Option<&KeyAction>,
        source: KeyboardEventSource,
    ) -> Option<ComboRelease> {
        let consume_key = if let Some(action) = fallback_action {
            self.captured &= !(1 << config.find_key_action_index(action)?);
            true
        } else {
            let member = self.repressed_member(source)?;
            self.repressed[member] = None;
            false
        };
        let all_released = self.captured == 0 && self.repressed.iter().all(Option::is_none);
        let release = self.is_triggered.then_some(ComboRelease {
            consume_key,
            release_output: all_released,
        });
        if all_released {
            self.reset();
        }
        release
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
        cnt > 0 && self.captured.count_ones() == cnt as u32
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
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

        assert!(state.update(&config, &a, KeyboardEvent::key(0, 0, true), 0));
        assert!(state.update(&config, &b, KeyboardEvent::key(0, 1, true), 0));
        assert!(state.is_all_pressed(&config));

        let output = state.trigger(&config);
        assert_eq!(output, KeyAction::No, "empty-output combo still emits nothing");
        assert!(
            state.is_triggered(),
            "a KC_NO combo must trigger so the release path consumes the releases"
        );
    }
}
