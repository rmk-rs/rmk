use rmk_types::action::KeyAction;
use rmk_types::combo::Combo;
use rmk_types::constants::MAX_COMBO_KEYS;

use crate::event::KeyboardEventSource;

/// Runtime state for a single combo slot, paired by index with `CombosConfig::combos`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ComboState {
    sources: [Option<KeyboardEventSource>; MAX_COMBO_KEYS],
    pub(crate) is_triggered: bool,
}

impl ComboState {
    pub(crate) fn press(&mut self, config: &Combo, action: &KeyAction, source: KeyboardEventSource) -> bool {
        if let Some(member) = config.find_key_action_index(action) {
            return *self.sources[member].get_or_insert(source) == source;
        }
        if !self.is_pending(config) {
            *self = Self::default();
        }
        false
    }

    pub(crate) fn member(&self, source: KeyboardEventSource) -> Option<usize> {
        self.sources.iter().position(|owner| *owner == Some(source))
    }

    /// Returns whether the output should release if a triggered combo owned this press.
    pub(crate) fn release(&mut self, source: KeyboardEventSource) -> Option<bool> {
        self.sources[self.member(source)?] = None;
        if !self.is_triggered {
            return None;
        }
        self.is_triggered = self.sources.iter().any(Option::is_some);
        Some(!self.is_triggered)
    }

    pub(crate) fn source_for(&self, config: &Combo, action: &KeyAction) -> Option<KeyboardEventSource> {
        self.sources[config.find_key_action_index(action)?]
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
    use crate::event::KeyboardEvent;

    #[test]
    fn triggered_combo_releases_output_after_last_member() {
        let actions = [HidKeyCode::A, HidKeyCode::B].map(|key| KeyAction::Single(Action::Key(KeyCode::Hid(key))));
        let config = Combo::new(actions, KeyAction::No, None);
        let mut state = ComboState::default();
        let first = KeyboardEvent::key(0, 0, true).source;
        let second = KeyboardEvent::key(0, 1, true).source;
        assert!(state.press(&config, &actions[0], first));
        assert!(state.press(&config, &actions[1], second));
        assert!(state.is_pending(&config));
        state.is_triggered = true;
        assert_eq!(state.release(first), Some(false));
        assert_eq!(state.release(second), Some(true));
    }
}
