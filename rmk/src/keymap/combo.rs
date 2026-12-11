use core::num::NonZeroU8;

use rmk_types::action::KeyAction;
use rmk_types::combo::Combo;
use rmk_types::constants::MAX_COMBO_KEYS;

/// Runtime state for a single combo slot, paired by index with `CombosConfig::combos`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ComboState {
    sources: [Option<NonZeroU8>; MAX_COMBO_KEYS],
    pub(crate) is_triggered: bool,
}

impl ComboState {
    pub(crate) fn press(&mut self, config: &Combo, action: &KeyAction, source: Option<NonZeroU8>) -> bool {
        if let Some((member, source)) = config.find_key_action_index(action).zip(source) {
            return *self.sources[member].get_or_insert(source) == source;
        }
        if !self.is_pending(config) {
            *self = Self::default();
        }
        false
    }

    pub(crate) fn member(&self, source: Option<NonZeroU8>) -> Option<usize> {
        let source = source?;
        self.sources.iter().position(|owner| *owner == Some(source))
    }

    /// Returns whether the output should release if a triggered combo owned this press.
    pub(crate) fn release(&mut self, source: Option<NonZeroU8>) -> Option<bool> {
        self.sources[self.member(source)?] = None;
        self.is_triggered
            .then(|| self.sources.iter().all(Option::is_none) && core::mem::take(&mut self.is_triggered))
    }

    pub(crate) fn is_pending(&self, config: &Combo) -> bool {
        !self.is_triggered && config.size() != 0 && self.sources[..config.size()].iter().all(Option::is_some)
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::action::Action;
    use rmk_types::keycode::{HidKeyCode, KeyCode};

    use super::*;

    #[test]
    fn triggered_combo_releases_output_after_last_member() {
        let actions = [HidKeyCode::A, HidKeyCode::B].map(|key| KeyAction::Single(Action::Key(KeyCode::Hid(key))));
        let config = Combo::new(actions, KeyAction::No, None);
        let mut state = ComboState::default();
        assert!(state.press(&config, &actions[0], NonZeroU8::new(1)));
        assert!(state.press(&config, &actions[1], NonZeroU8::new(2)));
        assert!(state.is_pending(&config));
        state.is_triggered = true;
        assert_eq!(state.release(NonZeroU8::new(1)), Some(false));
        assert_eq!(state.release(NonZeroU8::new(2)), Some(true));
    }
}
