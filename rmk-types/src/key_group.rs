//! Key groups for matching sets of keys by category, action, or matrix position.

use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use bitfield_struct::bitfield;
use heapless::{CapacityError, Vec};
use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use crate::action::Action;
use crate::constants::KEY_GROUP_ITEMS;
use crate::key_position::{Hand, KeyPos};
use crate::keycode::{HidKeyCode, KeyCode};
use crate::modifier::ModifierCombination;

/// Built-in key and hand categories packed into a `u16` bitfield.
///
/// Upper bits are reserved for future categories without breaking wire compatibility.
#[bitfield(u16, order = Lsb, defmt = cfg(feature = "defmt"))]
#[derive(MaxSize, Eq, PartialEq)]
pub struct BuiltinKeyGroup {
    /// `A..=Z`
    #[bits(1)]
    pub alpha: bool,
    /// `Kc1..=Kc0`
    #[bits(1)]
    pub number: bool,
    /// `Minus..=Slash` and `NonusBackslash`
    #[bits(1)]
    pub symbol: bool,
    /// `Insert..=Up`
    #[bits(1)]
    pub navigation: bool,
    /// `LCtrl..=RGui`, `Action::Modifier`, and `Action::OneShotModifier`
    #[bits(1)]
    pub modifier: bool,
    /// `KeyCode::Consumer(_)` and HID consumer aliases
    #[bits(1)]
    pub media: bool,
    /// `MouseUp..=MouseAccel2`
    #[bits(1)]
    pub mouse: bool,
    /// Matrix key assigned to `Hand::Left`
    #[bits(1)]
    pub left_hand: bool,
    /// Matrix key assigned to `Hand::Right`
    #[bits(1)]
    pub right_hand: bool,
    #[bits(7)]
    _reserved: u8,
}

// Named booleans for the host API; a packed u16 on the wire.
crate::bitfield_named_serde!(BuiltinKeyGroup, u16, serialize_u16, "BuiltinKeyGroup", {
    alpha = with_alpha,
    number = with_number,
    symbol = with_symbol,
    navigation = with_navigation,
    modifier = with_modifier,
    media = with_media,
    mouse = with_mouse,
    left_hand = with_left_hand,
    right_hand = with_right_hand,
});

impl BitOr for BuiltinKeyGroup {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self::from_bits((self.into_bits() | rhs.into_bits()) & Self::DEFINED_MASK)
    }
}

impl BitAnd for BuiltinKeyGroup {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self::from_bits(self.into_bits() & rhs.into_bits() & Self::DEFINED_MASK)
    }
}

impl BitOrAssign for BuiltinKeyGroup {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = *self | rhs;
    }
}

impl BitAndAssign for BuiltinKeyGroup {
    fn bitand_assign(&mut self, rhs: Self) {
        *self = *self & rhs;
    }
}

impl Not for BuiltinKeyGroup {
    type Output = Self;

    fn not(self) -> Self::Output {
        Self::from_bits(!self.into_bits() & Self::DEFINED_MASK)
    }
}

impl BuiltinKeyGroup {
    /// Prevents bitwise `Not` and other ops from setting reserved upper bits.
    const DEFINED_MASK: u16 = 0x01FF;

    pub const EMPTY: Self = Self::new();
    pub const ALPHA: Self = Self::new().with_alpha(true);
    pub const NUMBER: Self = Self::new().with_number(true);
    pub const SYMBOL: Self = Self::new().with_symbol(true);
    pub const NAVIGATION: Self = Self::new().with_navigation(true);
    pub const MODIFIER: Self = Self::new().with_modifier(true);
    pub const MEDIA: Self = Self::new().with_media(true);
    pub const MOUSE: Self = Self::new().with_mouse(true);
    pub const LEFT_HAND: Self = Self::new().with_left_hand(true);
    pub const RIGHT_HAND: Self = Self::new().with_right_hand(true);

    /// Const-compatible equivalent of `|`.
    pub const fn union(self, other: Self) -> Self {
        Self::from_bits((self.into_bits() | other.into_bits()) & Self::DEFINED_MASK)
    }

    pub const fn is_empty(self) -> bool {
        (self.into_bits() & Self::DEFINED_MASK) == 0
    }

    /// Returns `true` if `action` or `hand` belongs to any enabled built-in group.
    pub fn matches(self, action: Action, hand: Hand) -> bool {
        if self.is_empty() {
            return false;
        }
        if (self.left_hand() && hand == Hand::Left) || (self.right_hand() && hand == Hand::Right) {
            return true;
        }
        match action {
            Action::Key(KeyCode::Hid(hid)) => {
                if (HidKeyCode::A..=HidKeyCode::Z).contains(&hid) {
                    self.alpha()
                } else if (HidKeyCode::Kc1..=HidKeyCode::Kc0).contains(&hid) {
                    self.number()
                } else if (HidKeyCode::Minus..=HidKeyCode::Slash).contains(&hid) || hid == HidKeyCode::NonusBackslash {
                    self.symbol()
                } else if (HidKeyCode::Insert..=HidKeyCode::Up).contains(&hid) {
                    self.navigation()
                } else if hid.is_modifier() {
                    self.modifier()
                } else if hid.is_mouse_key() {
                    self.mouse()
                } else if hid.process_as_consumer().is_some() {
                    self.media()
                } else {
                    false
                }
            }
            Action::Key(KeyCode::Consumer(_)) => self.media(),
            Action::Modifier(_) | Action::OneShotModifier(_) => self.modifier(),
            _ => false,
        }
    }
}

/// Custom member of a [`KeyGroup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub enum KeyGroupItem {
    /// Matches an exact resolved [`Action`].
    Action(Action),
    /// Matches a physical matrix coordinate regardless of active layer or action.
    Pos(KeyPos),
}

impl From<Action> for KeyGroupItem {
    fn from(action: Action) -> Self {
        Self::Action(action)
    }
}

impl From<KeyPos> for KeyGroupItem {
    fn from(pos: KeyPos) -> Self {
        Self::Pos(pos)
    }
}

impl KeyGroupItem {
    /// Matches either the resolved action or the physical position, according to this item's variant.
    pub fn matches(self, action: Action, pos: Option<KeyPos>) -> bool {
        match self {
            Self::Action(a) => a == action,
            Self::Pos(p) => pos == Some(p),
        }
    }
}

/// Returns `true` if any item matches `action` or `pos`, or if a non-empty
/// `Action::Modifier(mods)` has all its bits covered by modifier items.
pub fn matches_items(items: impl IntoIterator<Item = KeyGroupItem>, action: Action, pos: Option<KeyPos>) -> bool {
    let mut covered_mods = ModifierCombination::new();
    for item in items {
        if item.matches(action, pos) {
            return true;
        }
        if let Action::Modifier(_) = action {
            match item {
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(hid))) => {
                    covered_mods |= hid.to_hid_modifiers();
                }
                KeyGroupItem::Action(Action::Modifier(m)) => {
                    covered_mods |= m;
                }
                _ => {}
            }
        }
    }
    if let Action::Modifier(mods) = action
        && mods.into_bits() != 0
    {
        return (mods & !covered_mods).into_bits() == 0;
    }
    false
}

/// A set of keys combining built-in groups with custom [`KeyGroupItem`] entries.
///
/// Used for configuration and API values. Runtime storage uses a compact handle
/// into a shared item pool; this type does not define a flash storage record.
#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct KeyGroup {
    pub builtin: BuiltinKeyGroup,
    #[cfg_attr(feature = "wasm", tsify(type = "KeyGroupItem[]"))]
    pub keys: Vec<KeyGroupItem, KEY_GROUP_ITEMS>,
}

impl KeyGroup {
    /// Returns a `'static` reference to an empty [`KeyGroup`] in `.rodata`.
    pub fn empty() -> &'static Self {
        static EMPTY: KeyGroup = KeyGroup::new();
        &EMPTY
    }

    /// Returns a `'static` reference to a [`KeyGroup`] matching [`BuiltinKeyGroup::MOUSE`] in `.rodata`.
    pub fn mouse() -> &'static Self {
        static MOUSE: KeyGroup = KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE);
        &MOUSE
    }

    pub const fn new() -> Self {
        Self {
            builtin: BuiltinKeyGroup::EMPTY,
            keys: Vec::new(),
        }
    }

    pub const fn from_builtin(builtin: BuiltinKeyGroup) -> Self {
        Self {
            builtin,
            keys: Vec::new(),
        }
    }

    pub const fn from_array<const M: usize>(builtin: BuiltinKeyGroup, keys: [KeyGroupItem; M]) -> Self {
        Self {
            builtin,
            keys: Vec::from_array(keys),
        }
    }

    pub fn from_parts(builtin: BuiltinKeyGroup, keys: &[KeyGroupItem]) -> Result<Self, CapacityError> {
        Ok(Self {
            builtin,
            keys: Vec::from_slice(keys)?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.builtin.is_empty() && self.keys.is_empty()
    }

    pub fn matches(&self, action: Action, pos: Option<KeyPos>, hand: Hand) -> bool {
        self.builtin.matches(action, hand) || matches_items(self.keys.iter().copied(), action, pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycode::{ConsumerKey, SystemControlKey};

    #[test]
    fn builtin_key_group_matches_categories() {
        assert!(BuiltinKeyGroup::ALPHA.matches(Action::Key(KeyCode::Hid(HidKeyCode::A)), Hand::Unknown));
        assert!(BuiltinKeyGroup::ALPHA.matches(Action::Key(KeyCode::Hid(HidKeyCode::Z)), Hand::Unknown));
        assert!(!BuiltinKeyGroup::ALPHA.matches(Action::Key(KeyCode::Hid(HidKeyCode::Kc1)), Hand::Unknown));

        assert!(BuiltinKeyGroup::NUMBER.matches(Action::Key(KeyCode::Hid(HidKeyCode::Kc0)), Hand::Unknown));
        assert!(BuiltinKeyGroup::SYMBOL.matches(Action::Key(KeyCode::Hid(HidKeyCode::Minus)), Hand::Unknown));
        assert!(BuiltinKeyGroup::SYMBOL.matches(Action::Key(KeyCode::Hid(HidKeyCode::NonusBackslash)), Hand::Unknown));
        assert!(BuiltinKeyGroup::NAVIGATION.matches(Action::Key(KeyCode::Hid(HidKeyCode::Up)), Hand::Unknown));
        assert!(BuiltinKeyGroup::NAVIGATION.matches(Action::Key(KeyCode::Hid(HidKeyCode::Insert)), Hand::Unknown));

        assert!(BuiltinKeyGroup::MODIFIER.matches(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)), Hand::Unknown));
        assert!(BuiltinKeyGroup::MODIFIER.matches(Action::Modifier(ModifierCombination::LSHIFT), Hand::Unknown));
        assert!(BuiltinKeyGroup::MODIFIER.matches(Action::OneShotModifier(ModifierCombination::LALT), Hand::Unknown));

        assert!(BuiltinKeyGroup::MEDIA.matches(Action::Key(KeyCode::Consumer(ConsumerKey::Mute)), Hand::Unknown));
        assert!(BuiltinKeyGroup::MEDIA.matches(Action::Key(KeyCode::Hid(HidKeyCode::AudioVolUp)), Hand::Unknown));
        assert!(!BuiltinKeyGroup::MEDIA.matches(
            Action::Key(KeyCode::SystemControl(SystemControlKey::Sleep)),
            Hand::Unknown
        ));

        assert!(BuiltinKeyGroup::MOUSE.matches(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1)), Hand::Unknown));
        assert!(BuiltinKeyGroup::MOUSE.matches(Action::Key(KeyCode::Hid(HidKeyCode::MouseWheelUp)), Hand::Unknown));

        // KeyWithModifier is not matched by bare alpha
        assert!(!BuiltinKeyGroup::ALPHA.matches(
            Action::KeyWithModifier(HidKeyCode::A, ModifierCombination::LCTRL),
            Hand::Unknown
        ));
    }

    #[test]
    fn builtin_key_group_matches_hands() {
        let left = BuiltinKeyGroup::LEFT_HAND;
        let right = BuiltinKeyGroup::RIGHT_HAND;
        assert!(left.matches(Action::LayerOn(1), Hand::Left));
        assert!(!left.matches(Action::LayerOn(1), Hand::Right));
        assert!(!left.matches(Action::LayerOn(1), Hand::Bilateral));
        assert!(!left.matches(Action::LayerOn(1), Hand::Unknown));
        assert!(right.matches(Action::No, Hand::Right));
        assert!(!right.matches(Action::No, Hand::Left));
    }

    #[test]
    fn builtin_not_masks_reserved_bits() {
        let all = !BuiltinKeyGroup::EMPTY;
        assert_eq!(all.into_bits(), BuiltinKeyGroup::DEFINED_MASK);
        assert_eq!((!all).into_bits(), 0);
    }

    #[test]
    fn key_group_matches_custom_actions_positions_and_modifiers() {
        let ctrl_c = Action::KeyWithModifier(HidKeyCode::C, ModifierCombination::LCTRL);
        let group = KeyGroup::from_parts(
            BuiltinKeyGroup::ALPHA | BuiltinKeyGroup::NUMBER,
            &[
                KeyGroupItem::Action(Action::LayerOn(2)),
                KeyGroupItem::Action(ctrl_c),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LShift))),
                KeyGroupItem::Pos(KeyPos { row: 3, col: 2 }),
            ],
        )
        .unwrap();

        assert!(group.matches(Action::Key(KeyCode::Hid(HidKeyCode::G)), None, Hand::Unknown));
        assert!(group.matches(Action::Key(KeyCode::Hid(HidKeyCode::Kc5)), None, Hand::Unknown));
        assert!(group.matches(Action::LayerOn(2), None, Hand::Unknown));
        assert!(!group.matches(Action::LayerOn(3), None, Hand::Unknown));
        assert!(group.matches(ctrl_c, None, Hand::Unknown));
        assert!(group.matches(
            Action::Modifier(ModifierCombination::LCTRL | ModifierCombination::LSHIFT),
            None,
            Hand::Unknown
        ));
        assert!(!group.matches(
            Action::Modifier(ModifierCombination::LCTRL | ModifierCombination::LALT),
            None,
            Hand::Unknown
        ));
        assert!(!group.matches(Action::Modifier(ModifierCombination::new()), None, Hand::Unknown));
        assert!(group.matches(Action::LayerOn(9), Some(KeyPos { row: 3, col: 2 }), Hand::Unknown));
        assert!(!group.matches(Action::LayerOn(9), Some(KeyPos { row: 3, col: 1 }), Hand::Unknown));
    }

    #[test]
    fn key_group_sizes_and_postcard_roundtrip() {
        let keys = [
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::A))),
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::S))),
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::D))),
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::F))),
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::G))),
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::J))),
        ];
        let custom = KeyGroup::from_parts(BuiltinKeyGroup::EMPTY, &keys).unwrap();
        assert!(custom.matches(Action::Key(KeyCode::Hid(HidKeyCode::A)), None, Hand::Unknown));
        assert!(!custom.matches(Action::Key(KeyCode::Hid(HidKeyCode::K)), None, Hand::Unknown));

        let builtin = KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE);
        assert!(builtin.matches(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1)), None, Hand::Unknown));
        assert!(!builtin.matches(Action::Key(KeyCode::Hid(HidKeyCode::A)), None, Hand::Unknown));

        let empty = KeyGroup::default();
        assert!(empty.is_empty());
        assert!(!empty.matches(Action::Key(KeyCode::Hid(HidKeyCode::A)), None, Hand::Unknown));

        assert_eq!(core::mem::size_of::<BuiltinKeyGroup>(), 2);
        assert_eq!(core::mem::size_of::<Action>(), 3);
        assert_eq!(core::mem::size_of::<KeyPos>(), 2);
        assert_eq!(core::mem::size_of::<KeyGroupItem>(), 3);
        let mut buf = [0u8; KeyGroup::POSTCARD_MAX_SIZE];
        for group in [empty, custom, builtin] {
            let encoded = postcard::to_slice(&group, &mut buf).unwrap();
            let decoded: KeyGroup = postcard::from_bytes(encoded).unwrap();
            assert_eq!(decoded, group);
        }
    }
}
