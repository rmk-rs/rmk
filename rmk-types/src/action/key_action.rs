//! Composite key actions stored in the keymap.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use super::Action;

/// A KeyAction is the action at a keyboard position, stored in keymap.
/// It can be a single action like triggering a key, or a composite keyboard action like tap/hold
#[derive(Debug, Copy, Clone, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub enum KeyAction {
    /// No action
    No,
    /// Transparent action, next layer will be checked
    Transparent,
    /// A single action, such as triggering a key, or activating a layer. Action is triggered when pressed and cancelled when released.
    Single(Action),
    /// Don't wait the release of the key, auto-release after a time threshold.
    Tap(Action),
    /// Tap hold action. The `u8` indexes the morse profile table; an index
    /// with no table entry (e.g. `u8::MAX`, which the default-profile macros
    /// emit) falls back to the default [`crate::morse::MorseProfile`].
    TapHold(Action, Action, u8),
    /// Morse action, references a morse configuration by index.
    Morse(u8),
    /// Sticky activation of a modifier, layer-on, or key-with-modifier action.
    /// The `u8` indexes the Sticky Key profile table; `u8::MAX` selects the
    /// default profile. An unavailable index also falls back to the default.
    Sticky(Action, u8),
}

impl KeyAction {
    /// Convert `KeyAction` to the internal `Action`.
    /// Valid for `Single` and `Tap`, and for default-profile `Sticky` one-shot
    /// layers and modifiers, which give `OneShotLayer` and `OneShotModifier`.
    /// Returns `Action::No` for other variants, including named-profile and tap-key Sticky.
    pub fn to_action(self) -> Action {
        match self {
            KeyAction::Single(a) | KeyAction::Tap(a) => a,
            KeyAction::Sticky(Action::LayerOn(layer), u8::MAX) => Action::OneShotLayer(layer),
            KeyAction::Sticky(Action::Modifier(modifiers), u8::MAX) => Action::OneShotModifier(modifiers),
            _ => Action::No,
        }
    }

    /// The canonical form: `Single(OneShotLayer | OneShotModifier)` becomes the
    /// equivalent default-profile `Sticky`; everything else is unchanged.
    pub const fn canonical(self) -> Self {
        match self {
            KeyAction::Single(action) => match action.one_shot_target() {
                Some(target) => KeyAction::Sticky(target, u8::MAX),
                None => self,
            },
            _ => self,
        }
    }

    /// 'morse' is an alias for the superset of tap dance and tap hold keys,
    /// since their handling have many similarities
    pub fn is_morse(&self) -> bool {
        matches!(self, KeyAction::TapHold(_, _, _) | KeyAction::Morse(_))
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, KeyAction::No)
    }
}

/// Combo and fork trigger matching compares tap/hold actions by their logical
/// actions while ignoring their timing-profile index. Sticky profiles remain
/// part of identity because they define release behavior, not only timing.
/// Keys are compared in [`KeyAction::canonical`] form, so
/// `Single(OneShotLayer(1))` equals `Sticky(LayerOn(1), u8::MAX)`.
///
/// This is intentional: a combo or fork may store a trigger with one profile
/// index, but if the user later rebinds the key's profile, the trigger should
/// still match. The profile is a per-key timing config, not part of the key's
/// logical identity.
impl PartialEq for KeyAction {
    fn eq(&self, other: &Self) -> bool {
        match (self.canonical(), other.canonical()) {
            (KeyAction::No, KeyAction::No) => true,
            (KeyAction::Transparent, KeyAction::Transparent) => true,
            (KeyAction::Single(a), KeyAction::Single(b)) => a == b,
            (KeyAction::Tap(a), KeyAction::Tap(b)) => a == b,
            (KeyAction::TapHold(a, b, _), KeyAction::TapHold(c, d, _)) => a == c && b == d,
            (KeyAction::Morse(a), KeyAction::Morse(b)) => a == b,
            (KeyAction::Sticky(a, profile_a), KeyAction::Sticky(b, profile_b)) => a == b && profile_a == profile_b,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycode::{HidKeyCode, KeyCode};
    use crate::modifier::ModifierCombination;

    #[test]
    fn one_shot_target_maps_layer_and_modifier_only() {
        assert_eq!(Action::OneShotLayer(3).one_shot_target(), Some(Action::LayerOn(3)));
        assert_eq!(
            Action::OneShotModifier(ModifierCombination::LSHIFT).one_shot_target(),
            Some(Action::Modifier(ModifierCombination::LSHIFT))
        );
        assert_eq!(Action::OneShotKey(HidKeyCode::A).one_shot_target(), None);
        assert_eq!(Action::LayerOn(3).one_shot_target(), None);
        assert_eq!(Action::Key(KeyCode::Hid(HidKeyCode::A)).one_shot_target(), None);
    }

    #[test]
    fn to_action_maps_default_profile_sticky_to_one_shot() {
        let shift = ModifierCombination::LSHIFT;
        assert_eq!(
            KeyAction::Sticky(Action::LayerOn(2), u8::MAX).to_action(),
            Action::OneShotLayer(2)
        );
        assert_eq!(
            KeyAction::Sticky(Action::Modifier(shift), u8::MAX).to_action(),
            Action::OneShotModifier(shift)
        );
        // Named profiles and tap keys are not one-shots.
        assert_eq!(KeyAction::Sticky(Action::LayerOn(2), 0).to_action(), Action::No);
        assert_eq!(KeyAction::Sticky(Action::Modifier(shift), 3).to_action(), Action::No);
        assert_eq!(
            KeyAction::Sticky(Action::KeyWithModifier(HidKeyCode::Tab, shift), u8::MAX).to_action(),
            Action::No
        );
        assert_eq!(
            KeyAction::Single(Action::OneShotLayer(2)).to_action(),
            Action::OneShotLayer(2)
        );
    }

    #[test]
    fn canonical_rewrites_single_one_shots_only() {
        let shift = ModifierCombination::LSHIFT;
        assert_eq!(
            KeyAction::Single(Action::OneShotLayer(1)).canonical(),
            KeyAction::Sticky(Action::LayerOn(1), u8::MAX)
        );
        assert!(matches!(
            KeyAction::Single(Action::OneShotModifier(shift)).canonical(),
            KeyAction::Sticky(Action::Modifier(m), u8::MAX) if m == shift
        ));
        for key_action in [
            KeyAction::No,
            KeyAction::Single(Action::OneShotKey(HidKeyCode::A)),
            KeyAction::Single(Action::LayerOn(1)),
            KeyAction::Tap(Action::OneShotLayer(1)),
            KeyAction::Sticky(Action::LayerOn(1), 4),
            KeyAction::Morse(2),
        ] {
            assert_eq!(key_action.canonical(), key_action);
        }
        assert!(matches!(
            KeyAction::Tap(Action::OneShotLayer(1)).canonical(),
            KeyAction::Tap(Action::OneShotLayer(1))
        ));
    }

    #[test]
    fn equality_treats_single_one_shot_as_default_profile_sticky() {
        let shift = ModifierCombination::LSHIFT;
        assert_eq!(
            KeyAction::Single(Action::OneShotLayer(1)),
            KeyAction::Sticky(Action::LayerOn(1), u8::MAX)
        );
        assert_eq!(
            KeyAction::Sticky(Action::Modifier(shift), u8::MAX),
            KeyAction::Single(Action::OneShotModifier(shift))
        );
        assert_ne!(
            KeyAction::Single(Action::OneShotLayer(1)),
            KeyAction::Sticky(Action::LayerOn(1), 0)
        );
        assert_ne!(
            KeyAction::Single(Action::OneShotLayer(1)),
            KeyAction::Sticky(Action::LayerOn(2), u8::MAX)
        );
        assert_ne!(
            KeyAction::Single(Action::OneShotLayer(1)),
            KeyAction::Single(Action::LayerOn(1))
        );
        assert_ne!(
            KeyAction::Tap(Action::OneShotLayer(1)),
            KeyAction::Sticky(Action::LayerOn(1), u8::MAX)
        );
    }
}
