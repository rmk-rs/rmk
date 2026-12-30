//! Key groups for matching sets of keys by category, action, or matrix position.

use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use bitfield_struct::bitfield;
use heapless::Vec;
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
    /// `LCtrl..=RGui` and `Action::Modifier`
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
crate::bitfield_named_serde!(BuiltinKeyGroup, "BuiltinKeyGroup", {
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
        self.union(rhs)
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

    /// Returns `true` if `hand` belongs to an enabled hand group.
    pub fn matches_hand(self, hand: Hand) -> bool {
        (self.left_hand() && hand == Hand::Left) || (self.right_hand() && hand == Hand::Right)
    }

    /// Returns `true` if `action` belongs to an enabled action category.
    pub fn matches_action(self, action: Action) -> bool {
        if self.is_empty() {
            return false;
        }
        match action {
            Action::Key(KeyCode::Hid(hid)) => {
                if HidKeyCode::A <= hid && hid <= HidKeyCode::Z {
                    self.alpha()
                } else if HidKeyCode::Kc1 <= hid && hid <= HidKeyCode::Kc0 {
                    self.number()
                } else if (HidKeyCode::Minus <= hid && hid <= HidKeyCode::Slash) || hid == HidKeyCode::NonusBackslash {
                    self.symbol()
                } else if HidKeyCode::Insert <= hid && hid <= HidKeyCode::Up {
                    self.navigation()
                } else if hid.is_modifier() {
                    self.modifier()
                } else if hid.is_mouse_key() {
                    self.mouse()
                } else {
                    self.media() && hid.process_as_consumer().is_some()
                }
            }
            Action::Key(KeyCode::Consumer(_)) => self.media(),
            Action::Modifier(mods) => mods.into_bits() != 0 && self.modifier(),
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

/// Returns `true` if any item matches `action` or `pos`, or if a non-empty
/// `Action::Modifier(mods)` has all its bits covered by modifier items.
pub fn matches_items(
    items: impl IntoIterator<Item = KeyGroupItem>,
    action: Option<Action>,
    pos: Option<KeyPos>,
) -> bool {
    let mut covered_mods = ModifierCombination::new();
    for item in items {
        match item {
            KeyGroupItem::Action(a) => {
                if action == Some(a) {
                    return true;
                }
                if let Some(Action::Modifier(_)) = action {
                    match a {
                        Action::Key(KeyCode::Hid(hid)) => covered_mods |= hid.to_hid_modifiers(),
                        Action::KeyWithModifier(hid, m) if hid == HidKeyCode::No || hid.is_modifier() => {
                            covered_mods |= m | hid.to_hid_modifiers();
                        }
                        Action::Modifier(m) => covered_mods |= m,
                        _ => {}
                    }
                }
            }
            KeyGroupItem::Pos(p) => {
                if pos == Some(p) {
                    return true;
                }
            }
        }
    }
    if let Some(Action::Modifier(mods)) = action
        && mods.into_bits() != 0
    {
        return (mods & !covered_mods).into_bits() == 0;
    }
    false
}

/// A set of keys combining built-in groups with custom [`KeyGroupItem`] entries.
///
/// Used for configuration, host APIs, and storage records. Runtime matching uses
/// a compact handle into a shared item pool.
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

    pub fn is_empty(&self) -> bool {
        self.builtin.is_empty() && self.keys.is_empty()
    }

    pub fn matches(&self, action: Option<Action>, pos: Option<KeyPos>, hand: Hand) -> bool {
        self.builtin.matches_hand(hand)
            || action.is_some_and(|a| self.builtin.matches_action(a))
            || matches_items(self.keys.iter().copied(), action, pos)
    }
}

/// Usage of the firmware's shared key group pool, in entries.
///
/// Each group with custom items takes one entry per item plus a terminator; built-in groups
/// take none.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
pub struct KeyGroupPoolUsage {
    /// Entries in use, `reusable` ones included.
    pub used: u16,
    /// Single-entry slots left between groups by a cleared group; the next new group fills one.
    pub reusable: u16,
}

impl KeyGroupPoolUsage {
    /// Whether replacing group `old` with `new` fits a pool of `capacity` entries.
    pub fn fits(&self, capacity: u16, old: &KeyGroup, new: &KeyGroup) -> bool {
        let (old, new) = (old.keys.len(), new.keys.len());
        // A group with custom items is resized in place; a new one fills a reusable slot or
        // appends its items and terminator.
        let need = if old > 0 || new == 0 {
            new.saturating_sub(old)
        } else {
            new + usize::from(self.reusable == 0)
        };
        usize::from(self.used) + need <= usize::from(capacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycode::{ConsumerKey, SystemControlKey};

    #[test]
    fn builtin_key_group_matches_categories() {
        assert!(BuiltinKeyGroup::ALPHA.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::A))));
        assert!(BuiltinKeyGroup::ALPHA.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::Z))));
        assert!(!BuiltinKeyGroup::ALPHA.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::Kc1))));

        assert!(BuiltinKeyGroup::NUMBER.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::Kc0))));
        assert!(BuiltinKeyGroup::SYMBOL.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::Minus))));
        assert!(BuiltinKeyGroup::SYMBOL.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::NonusBackslash))));
        assert!(BuiltinKeyGroup::NAVIGATION.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::Up))));
        assert!(BuiltinKeyGroup::NAVIGATION.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::Insert))));

        assert!(BuiltinKeyGroup::MODIFIER.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))));
        assert!(BuiltinKeyGroup::MODIFIER.matches_action(Action::Modifier(ModifierCombination::LSHIFT)));

        assert!(BuiltinKeyGroup::MEDIA.matches_action(Action::Key(KeyCode::Consumer(ConsumerKey::Mute))));
        assert!(BuiltinKeyGroup::MEDIA.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::AudioVolUp))));
        assert!(!BuiltinKeyGroup::MEDIA.matches_action(Action::Key(KeyCode::SystemControl(SystemControlKey::Sleep))));

        assert!(BuiltinKeyGroup::MOUSE.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1))));
        assert!(BuiltinKeyGroup::MOUSE.matches_action(Action::Key(KeyCode::Hid(HidKeyCode::MouseWheelUp))));

        // KeyWithModifier is not matched by bare alpha
        assert!(
            !BuiltinKeyGroup::ALPHA.matches_action(Action::KeyWithModifier(HidKeyCode::A, ModifierCombination::LCTRL))
        );
    }

    #[test]
    fn builtin_key_group_matches_hands() {
        let left = BuiltinKeyGroup::LEFT_HAND;
        let right = BuiltinKeyGroup::RIGHT_HAND;
        assert!(left.matches_hand(Hand::Left));
        assert!(!left.matches_hand(Hand::Right));
        assert!(!left.matches_hand(Hand::Bilateral));
        assert!(!left.matches_hand(Hand::Unknown));
        assert!(right.matches_hand(Hand::Right));
        assert!(!right.matches_hand(Hand::Left));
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
        let group = KeyGroup::from_array(
            BuiltinKeyGroup::ALPHA | BuiltinKeyGroup::NUMBER,
            [
                KeyGroupItem::Action(Action::No),
                KeyGroupItem::Action(Action::LayerOn(2)),
                KeyGroupItem::Action(ctrl_c),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LShift))),
                KeyGroupItem::Pos(KeyPos { row: 3, col: 2 }),
            ],
        );

        assert!(group.matches(Some(Action::Key(KeyCode::Hid(HidKeyCode::G))), None, Hand::Unknown));
        assert!(group.matches(Some(Action::Key(KeyCode::Hid(HidKeyCode::Kc5))), None, Hand::Unknown));
        assert!(group.matches(Some(Action::LayerOn(2)), None, Hand::Unknown));
        assert!(!group.matches(Some(Action::LayerOn(3)), None, Hand::Unknown));
        assert!(group.matches(Some(ctrl_c), None, Hand::Unknown));
        assert!(group.matches(
            Some(Action::Modifier(
                ModifierCombination::LCTRL | ModifierCombination::LSHIFT
            )),
            None,
            Hand::Unknown
        ));
        assert!(!group.matches(
            Some(Action::Modifier(ModifierCombination::LCTRL | ModifierCombination::LALT)),
            None,
            Hand::Unknown
        ));
        assert!(!group.matches(Some(Action::Modifier(ModifierCombination::new())), None, Hand::Unknown));
        assert!(group.matches(None, Some(KeyPos { row: 3, col: 2 }), Hand::Unknown));
        assert!(!group.matches(None, Some(KeyPos { row: 3, col: 1 }), Hand::Unknown));

        let wm_items = [
            KeyGroupItem::Action(Action::KeyWithModifier(HidKeyCode::LCtrl, ModifierCombination::LSHIFT)),
            KeyGroupItem::Action(Action::KeyWithModifier(HidKeyCode::C, ModifierCombination::LALT)),
        ];
        assert!(matches_items(
            wm_items,
            Some(Action::Modifier(
                ModifierCombination::LCTRL | ModifierCombination::LSHIFT
            )),
            None,
        ));
        assert!(!matches_items(
            wm_items,
            Some(Action::Modifier(ModifierCombination::LALT)),
            None,
        ));
    }

    #[test]
    fn key_group_sizes_and_postcard_roundtrip() {
        let custom = KeyGroup::from_array(
            BuiltinKeyGroup::EMPTY,
            [
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::A))),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::S))),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::D))),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::F))),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::G))),
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::J))),
            ],
        );
        assert!(custom.matches(Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));
        assert!(!custom.matches(Some(Action::Key(KeyCode::Hid(HidKeyCode::K))), None, Hand::Unknown));

        let builtin = KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE);
        assert!(builtin.matches(
            Some(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1))),
            None,
            Hand::Unknown
        ));
        assert!(!builtin.matches(Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));

        let empty = KeyGroup::default();
        assert!(empty.is_empty());
        assert!(!empty.matches(Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));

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

    #[test]
    fn key_group_fits_checks_both_pool_capacity_and_per_group_limit() {
        let group = |n: usize| {
            let mut g = KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE);
            for col in 0..n {
                g.keys
                    .push(KeyGroupItem::Pos(KeyPos { row: 0, col: col as u8 }))
                    .unwrap();
            }
            g
        };
        // Growing or shrinking an existing group: only the net delta counts.
        assert!(key_group_fits(10, 16, 8, &group(2), &group(4)));
        assert!(!key_group_fits(10, 16, 8, &group(2), &group(5)));
        assert!(key_group_fits(10, 16, 10, &group(4), &group(1)));
        // Clearing or built-in only: always fits, even in a zero-capacity pool.
        assert!(key_group_fits(10, 16, 10, &group(3), &group(0)));
        assert!(key_group_fits(0, 16, 0, &group(0), &group(0)));
        // New group takes exactly `new.keys.len()` entries (no terminator).
        assert!(key_group_fits(10, 16, 8, &group(0), &group(2)));
        assert!(!key_group_fits(10, 16, 8, &group(0), &group(3)));
        // Single-group `max_key_group_items` is enforced even when the pool has room.
        assert!(key_group_fits(32, 3, 0, &group(0), &group(3)));
        assert!(!key_group_fits(32, 3, 0, &group(0), &group(4)));
    }
}
