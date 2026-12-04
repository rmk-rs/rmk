//! Keyboard control actions.

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

/// Actions for controlling the keyboard or changing the keyboard's state, for example, enable/disable a particular function
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "_codegen", derive(strum::VariantNames))]
#[non_exhaustive]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub enum KeyboardAction {
    /// Jump to the bootloader on key release, for firmware flashing
    Bootloader,
    /// Reboot the keyboard on key release
    Reboot,
    /// Reset the storage to default on key release, requires the `storage` feature
    ClearEeprom,
    /// Enable combos
    ComboOn,
    /// Disable combos
    ComboOff,
    /// Toggle combos
    ComboToggle,
    /// Toggle Caps Word
    CapsWordToggle,
    /// Ask split peripheral `id` to enter its bootloader on key release.
    /// Requires the `split_peripheral_bootloader` feature on both halves.
    /// Host builds expose the wire type without enabling firmware execution.
    #[cfg(any(feature = "split_peripheral_bootloader", feature = "host_no_alloc"))]
    PeripheralBootloader(u8),
}

#[cfg(test)]
mod tests {
    use super::KeyboardAction;

    #[test]
    fn existing_keyboard_actions_keep_their_wire_discriminants() {
        for (byte, action) in [
            KeyboardAction::Bootloader,
            KeyboardAction::Reboot,
            KeyboardAction::ClearEeprom,
            KeyboardAction::ComboOn,
            KeyboardAction::ComboOff,
            KeyboardAction::ComboToggle,
            KeyboardAction::CapsWordToggle,
        ]
        .into_iter()
        .enumerate()
        {
            let mut buffer = [0; 8];
            assert_eq!(postcard::to_slice(&action, &mut buffer).unwrap(), &[byte as u8]);
            assert_eq!(postcard::from_bytes::<KeyboardAction>(&[byte as u8]).unwrap(), action);
        }
    }

    #[cfg(any(feature = "split_peripheral_bootloader", feature = "host_no_alloc"))]
    #[test]
    fn peripheral_bootloader_preserves_the_explicit_target_on_the_wire() {
        let mut buffer = [0; 8];
        assert_eq!(
            postcard::to_slice(&KeyboardAction::PeripheralBootloader(3), &mut buffer).unwrap(),
            &[7, 3]
        );
        assert_eq!(
            postcard::from_bytes::<KeyboardAction>(&[7, 3]).unwrap(),
            KeyboardAction::PeripheralBootloader(3)
        );
    }

    #[cfg(not(any(feature = "split_peripheral_bootloader", feature = "host_no_alloc")))]
    #[test]
    fn peripheral_bootloader_cannot_be_deserialized_without_opt_in() {
        assert!(postcard::from_bytes::<KeyboardAction>(&[7, 0]).is_err());
    }
}
