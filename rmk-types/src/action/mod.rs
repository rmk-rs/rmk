//! Keyboard actions and behaviors.
//!
//! This module defines the core action system used in RMK firmware.
//! Actions represent what happens when a key is pressed, from simple key
//! presses to complex behaviors like tap-hold, layer switching, and macros.
//!
//! Key types:
//! - [`Action`] - Single basic operations (key press, layer switch, macro trigger, etc.)
//! - [`KeyAction`] - Composite behaviors stored in the keymap (tap-hold, morse, etc.)
//! - [`EncoderAction`] - Rotary encoder actions
//! - [`TouchAction`] - Touchpad gesture actions
//! - [`LightAction`] - Light control actions
//! - [`KeyboardAction`] - Keyboard control actions (reboot, toggle features, etc.)
//! - [`crate::morse::MorseProfile`] / [`crate::morse::MorseMode`] - Morse/tap-hold timing configuration

mod encoder;
mod key_action;
mod keyboard;
mod light;
mod touch;

pub use encoder::EncoderAction;
pub use key_action::KeyAction;
pub use keyboard::KeyboardAction;
pub use light::LightAction;
use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};
pub use touch::{TouchAction, TouchGesture};

use crate::keycode::{HidKeyCode, KeyCode, SpecialKey};
use crate::modifier::ModifierCombination;
#[cfg(feature = "steno")]
use crate::steno::StenoKey;

/// A single basic action that a keyboard can execute.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub enum Action {
    /// Default action, no action.
    No,
    /// A normal key stroke, uses for all keycodes defined in `KeyCode` enum, including mouse key, consumer/system control, etc.
    Key(KeyCode),
    /// Modifier Combination, used in tap hold
    Modifier(ModifierCombination),
    /// Key stroke with modifier combination triggered. Modifiers only apply to
    /// HID keyboard keys, so this carries a [`HidKeyCode`] rather than a full [`KeyCode`].
    KeyWithModifier(HidKeyCode, ModifierCombination),
    /// Activate a layer
    LayerOn(u8),
    /// Activate a layer with modifier combination triggered.
    LayerOnWithModifier(u8, ModifierCombination),
    /// Deactivate a layer
    LayerOff(u8),
    /// Toggle a layer
    LayerToggle(u8),
    /// Set default layer
    DefaultLayer(u8),
    /// Activate a layer and deactivate all other layers(except default layer)
    LayerToggleOnly(u8),
    TriLayerLower,
    TriLayerUpper,
    /// Triggers the Macro at the 'index'.
    TriggerMacro(u8),
    /// Oneshot layer, keep the layer active until the next key is triggered.
    OneShotLayer(u8),
    /// Oneshot modifier, keep the modifier active until the next key is triggered.
    OneShotModifier(ModifierCombination),
    /// Oneshot key, keep the key active until the next key is triggered.
    OneShotKey(HidKeyCode),
    /// Actions for controlling lights
    Light(LightAction),
    /// Actions for controlling the keyboard
    KeyboardControl(KeyboardAction),
    /// Special Keys
    Special(SpecialKey),
    /// User Keys
    User(u8),
    /// Set the default layer and persist it to storage; restored on next boot.
    ///
    /// Runtime behavior matches [`Action::DefaultLayer`]; additionally persisted to flash.
    PersistentDefaultLayer(u8),
    /// A Plover HID stenography key. Each press/release updates the live chord
    /// bitmap, which is sent to the host on every change; Plover accumulates
    /// the bitmap and decides when a stroke is complete.
    #[cfg(feature = "steno")]
    Steno(StenoKey),
}

impl Action {
    /// Collapse statically equivalent HID aliases (`No`, modifiers, and bare
    /// consumer/system-control keycodes) into their canonical [`Action`] variants.
    ///
    /// Dynamic actions such as `Again`, `Repeat`, and `GraveEscape` are preserved.
    pub fn canonicalize(self) -> Self {
        let (key, mods) = match self {
            Self::Key(KeyCode::Hid(key)) => (key, ModifierCombination::new()),
            Self::KeyWithModifier(key, mods) => (key, mods),
            Self::LayerOnWithModifier(layer, mods) if mods.into_bits() == 0 => return Self::LayerOn(layer),
            _ => return self,
        };
        let has_mods = mods.into_bits() != 0;
        if key == HidKeyCode::No {
            return if has_mods { Self::Modifier(mods) } else { Self::No };
        }
        if key.is_modifier() {
            return Self::Modifier(mods | key.to_hid_modifiers());
        }
        if !has_mods {
            if let Some(c) = key.process_as_consumer() {
                return Self::Key(KeyCode::Consumer(c));
            }
            if let Some(s) = key.process_as_system_control() {
                return Self::Key(KeyCode::SystemControl(s));
            }
        }
        if has_mods {
            Self::KeyWithModifier(key, mods)
        } else {
            Self::Key(KeyCode::Hid(key))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycode::{ConsumerKey, SystemControlKey};

    #[test]
    fn canonicalize_collapses_static_hid_aliases() {
        use Action::{Key, KeyWithModifier as Wm, LayerOn, LayerOnWithModifier as Lm, Modifier, No, Special};
        use HidKeyCode as H;
        use KeyCode::{Consumer, Hid, SystemControl};
        use ModifierCombination as M;

        for (input, expected) in [
            (Key(Hid(H::No)), No),
            (Wm(H::No, M::LSHIFT), Modifier(M::LSHIFT)),
            (Key(Hid(H::LShift)), Modifier(M::LSHIFT)),
            (Wm(H::LShift, M::LCTRL), Modifier(M::LSHIFT | M::LCTRL)),
            (Key(Hid(H::AudioVolUp)), Key(Consumer(ConsumerKey::VolumeIncrement))),
            (Key(Hid(H::SystemSleep)), Key(SystemControl(SystemControlKey::Sleep))),
            (Lm(2, M::new()), LayerOn(2)),
            // Dynamic keys remain intact for static identity comparisons.
            (Key(Hid(H::Again)), Key(Hid(H::Again))),
            (Special(SpecialKey::GraveEscape), Special(SpecialKey::GraveEscape)),
        ] {
            assert_eq!(input.canonicalize(), expected);
        }
    }
}
