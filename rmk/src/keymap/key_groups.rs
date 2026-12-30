//! Compact in-RAM storage for [`KeyGroup`]s backed by a single shared pool.

use rmk_types::action::Action;
use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem, matches_items};
use rmk_types::key_position::{Hand, KeyPos};

/// Total runtime [`KeyGroup`] owners across all enabled features.
#[cfg(feature = "host")]
pub(crate) const NUM_KEY_GROUPS: usize = crate::MAX_AUTO_MOUSE_LAYERS
    + if cfg!(feature = "rynk") {
        crate::MAX_STICKY_PROFILES + 1
    } else {
        0
    };

/// Shared key-group storage owned by [`KeymapData`](super::KeymapData).
#[cfg(feature = "host")]
pub(crate) type KeymapKeyGroups = KeyGroupPool<NUM_KEY_GROUPS, { crate::KEY_GROUP_POOL_SIZE }>;

/// Typed owner slot in [`KeymapKeyGroups`]; every runtime key-group feature registers here
/// so compaction updates every handle automatically.
#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug)]
pub(crate) enum KeyGroupId {
    AutoMouse(usize),
    #[cfg(feature = "rynk")]
    Sticky(u8),
}

#[cfg(feature = "host")]
impl KeyGroupId {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::AutoMouse(i) => i,
            #[cfg(feature = "rynk")]
            Self::Sticky(profile) => crate::MAX_AUTO_MOUSE_LAYERS + (profile as usize).min(crate::MAX_STICKY_PROFILES),
        }
    }
}

/// Per-owner handle into the packed pool; `len == 0` for built-in-only groups.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
struct KeyGroupHandle {
    builtin: BuiltinKeyGroup,
    offset: u16,
    len: u8,
}

impl KeyGroupHandle {
    const EMPTY: Self = Self {
        builtin: BuiltinKeyGroup::EMPTY,
        offset: 0,
        len: 0,
    };
}

/// Flat pool storing each owner's custom items contiguously without terminators or fragmentation.
///
/// Growing, shrinking, or clearing an owner splices `pool[..used]` and shifts later handles'
/// offsets in place; built-in-only groups consume zero pool entries.
pub(crate) struct KeyGroupPool<const SLOTS: usize, const CAP: usize> {
    handles: [KeyGroupHandle; SLOTS],
    pool: [KeyGroupItem; CAP],
    used: u16,
}

impl<const SLOTS: usize, const CAP: usize> KeyGroupPool<SLOTS, CAP> {
    pub(crate) const fn new() -> Self {
        const {
            core::assert!(CAP <= u16::MAX as usize, "key group pool exceeds u16 indexing");
        }
        Self {
            handles: [KeyGroupHandle::EMPTY; SLOTS],
            pool: [KeyGroupItem::Action(Action::No); CAP],
            used: 0,
        }
    }

    pub(crate) fn used(&self) -> u16 {
        self.used
    }

    fn slice(&self, idx: usize) -> &[KeyGroupItem] {
        let h = self.handles[idx];
        let start = usize::from(h.offset);
        &self.pool[start..start + usize::from(h.len)]
    }

    /// Replaces owner `idx` in place; leaves the pool unchanged and returns `false` if full.
    pub(crate) fn update(&mut self, idx: usize, group: &KeyGroup) -> bool {
        let old = self.handles[idx];
        let old_len = usize::from(old.len);
        let new_len = group.keys.len();
        let used = usize::from(self.used);
        let new_used = used - old_len + new_len;
        if new_used > CAP {
            return false;
        }

        let new_offset = if old_len == 0 {
            if new_len > 0 {
                self.pool[used..used + new_len].copy_from_slice(&group.keys);
            }
            if new_len == 0 { 0 } else { used as u16 }
        } else {
            let old_offset = usize::from(old.offset);
            if new_len != old_len {
                self.pool.copy_within(old_offset + old_len..used, old_offset + new_len);
                for h in &mut self.handles {
                    if h.len > 0 && usize::from(h.offset) > old_offset {
                        h.offset = (usize::from(h.offset) - old_len + new_len) as u16;
                    }
                }
            }
            self.pool[old_offset..old_offset + new_len].copy_from_slice(&group.keys);
            if new_len == 0 { 0 } else { old_offset as u16 }
        };

        self.handles[idx] = KeyGroupHandle {
            builtin: group.builtin,
            offset: new_offset,
            len: new_len as u8,
        };
        self.used = new_used as u16;
        true
    }

    /// Replaces owner `idx`; if the pool is full, keeps `group.builtin` and returns `false`.
    pub(crate) fn store(&mut self, idx: usize, group: &KeyGroup) -> bool {
        if self.update(idx, group) {
            return true;
        }
        // Clearing custom items shrinks usage and always succeeds.
        self.update(idx, &KeyGroup::from_builtin(group.builtin));
        false
    }

    pub(crate) fn read(&self, idx: usize) -> KeyGroup {
        let mut keys = heapless::Vec::new();
        let _ = keys.extend_from_slice(self.slice(idx));
        KeyGroup {
            builtin: self.handles[idx].builtin,
            keys,
        }
    }

    pub(crate) fn matches(&self, idx: usize, action: Option<Action>, pos: Option<KeyPos>, hand: Hand) -> bool {
        let h = self.handles[idx];
        h.builtin.matches_hand(hand)
            || action.is_some_and(|a| h.builtin.matches_action(a))
            || (h.len > 0 && matches_items(self.slice(idx).iter().copied(), action, pos))
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::keycode::{HidKeyCode, KeyCode};

    use super::*;

    fn key(hid: HidKeyCode) -> KeyGroupItem {
        KeyGroupItem::Action(Action::Key(KeyCode::Hid(hid)))
    }

    #[test]
    fn builtin_only_groups_consume_zero_pool_entries() {
        let mut pool = KeyGroupPool::<3, 8>::new();

        assert!(pool.store(0, &KeyGroup::from_builtin(BuiltinKeyGroup::ALPHA)));
        assert!(pool.store(1, &KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE)));
        assert!(pool.store(2, &KeyGroup::from_builtin(BuiltinKeyGroup::NUMBER)));

        assert_eq!(pool.used(), 0);
        assert!(pool.matches(0, Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));
        assert!(pool.matches(
            1,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1))),
            None,
            Hand::Unknown
        ));
        assert!(!pool.matches(1, Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));
    }

    #[test]
    fn zero_capacity_pool_supports_builtin_only_groups() {
        let mut pool = KeyGroupPool::<2, 0>::new();

        assert!(pool.update(0, &KeyGroup::from_builtin(BuiltinKeyGroup::MODIFIER)));
        assert!(!pool.update(
            1,
            &KeyGroup::from_array(BuiltinKeyGroup::LEFT_HAND, [key(HidKeyCode::A)])
        ));
        assert_eq!(pool.read(1), KeyGroup::new());
        assert!(!pool.store(
            1,
            &KeyGroup::from_array(BuiltinKeyGroup::LEFT_HAND, [key(HidKeyCode::A)])
        ));
        assert_eq!(pool.read(1), KeyGroup::from_builtin(BuiltinKeyGroup::LEFT_HAND));
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn store_keeps_builtin_groups_when_pool_is_full() {
        let mut pool = KeyGroupPool::<1, 1>::new();

        let group = KeyGroup::from_array(BuiltinKeyGroup::MOUSE, [key(HidKeyCode::A), key(HidKeyCode::S)]);
        assert!(!pool.store(0, &group));
        assert_eq!(pool.used(), 0);
        assert!(pool.matches(
            0,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1))),
            None,
            Hand::Unknown
        ));
        assert!(!pool.matches(0, Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));
    }

    #[test]
    fn pool_grows_shrinks_and_compacts_without_fragmentation() {
        let mut pool = KeyGroupPool::<3, 8>::new();

        assert!(pool.store(
            0,
            &KeyGroup::from_array(BuiltinKeyGroup::EMPTY, [key(HidKeyCode::A), key(HidKeyCode::S)])
        ));
        assert!(pool.store(
            1,
            &KeyGroup::from_array(
                BuiltinKeyGroup::MOUSE,
                [key(HidKeyCode::LCtrl), KeyGroupItem::Pos(KeyPos { row: 1, col: 0 })],
            )
        ));
        assert_eq!(pool.used(), 4);

        let asdfgj = KeyGroup::from_array(
            BuiltinKeyGroup::EMPTY,
            [
                key(HidKeyCode::A),
                key(HidKeyCode::S),
                key(HidKeyCode::D),
                key(HidKeyCode::F),
                key(HidKeyCode::G),
                key(HidKeyCode::J),
            ],
        );
        assert!(pool.update(0, &asdfgj));
        assert_eq!(pool.used(), 8);
        assert_eq!(pool.read(0), asdfgj);
        assert!(pool.matches(0, Some(Action::Key(KeyCode::Hid(HidKeyCode::J))), None, Hand::Unknown));
        assert!(pool.matches(1, None, Some(KeyPos { row: 1, col: 0 }), Hand::Unknown));
        assert!(pool.matches(
            1,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
            None,
            Hand::Unknown
        ));

        let too_big = KeyGroup::from_array(
            BuiltinKeyGroup::EMPTY,
            [
                key(HidKeyCode::A),
                key(HidKeyCode::S),
                key(HidKeyCode::D),
                key(HidKeyCode::F),
                key(HidKeyCode::G),
                key(HidKeyCode::J),
                key(HidKeyCode::K),
            ],
        );
        assert!(!pool.update(0, &too_big));
        assert_eq!(pool.read(0), asdfgj);

        // Clearing an earlier group compacts the pool immediately and shifts later handles down.
        assert!(pool.update(0, &KeyGroup::from_builtin(BuiltinKeyGroup::ALPHA)));
        assert_eq!(pool.used(), 2);
        assert_eq!(pool.read(0), KeyGroup::from_builtin(BuiltinKeyGroup::ALPHA));
        assert!(pool.matches(
            1,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
            None,
            Hand::Unknown
        ));
        assert!(pool.matches(1, None, Some(KeyPos { row: 1, col: 0 }), Hand::Unknown));

        assert!(pool.store(2, &KeyGroup::from_array(BuiltinKeyGroup::EMPTY, [key(HidKeyCode::Z)])));
        assert_eq!(pool.used(), 3);
        assert!(pool.matches(2, Some(Action::Key(KeyCode::Hid(HidKeyCode::Z))), None, Hand::Unknown));

        // Clearing the middle group compacts slot 2 without disturbing it.
        assert!(pool.update(1, &KeyGroup::new()));
        assert_eq!(pool.used(), 1);
        assert!(pool.matches(2, Some(Action::Key(KeyCode::Hid(HidKeyCode::Z))), None, Hand::Unknown));
        assert!(pool.update(2, &KeyGroup::new()));
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn action_no_is_preserved_as_a_normal_item() {
        let mut pool = KeyGroupPool::<1, 8>::new();

        let group = KeyGroup::from_array(
            BuiltinKeyGroup::EMPTY,
            [KeyGroupItem::Action(Action::No), key(HidKeyCode::A)],
        );
        assert!(pool.store(0, &group));
        assert_eq!(pool.read(0), group);
        assert!(pool.matches(0, Some(Action::No), None, Hand::Unknown));
        assert!(!pool.matches(0, None, Some(KeyPos { row: 0, col: 0 }), Hand::Unknown));
        assert!(pool.matches(0, Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));
        assert!(!pool.matches(0, Some(Action::Key(KeyCode::Hid(HidKeyCode::B))), None, Hand::Unknown));
    }

    #[test]
    fn pool_supports_more_than_256_groups() {
        let mut pool = KeyGroupPool::<300, 300>::new();

        for i in 0..300 {
            let group = KeyGroup::from_array(
                BuiltinKeyGroup::EMPTY,
                [KeyGroupItem::Pos(KeyPos {
                    row: (i / 256) as u8,
                    col: (i % 256) as u8,
                })],
            );
            assert!(pool.store(i, &group), "slot {i}");
        }
        assert_eq!(pool.used(), 300);
        assert!(pool.matches(299, None, Some(KeyPos { row: 1, col: 43 }), Hand::Unknown));
        assert!(!pool.matches(299, None, Some(KeyPos { row: 1, col: 42 }), Hand::Unknown));
    }
}
