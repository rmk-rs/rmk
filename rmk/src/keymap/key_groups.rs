//! Compact in-RAM storage for [`KeyGroup`]s backed by a single shared pool.

use rmk_types::action::Action;
use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem, matches_items};
use rmk_types::positional::{Hand, KeyPos};

/// In-RAM [`KeyGroup`] handle; `slot == None` when no custom items are stored.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct StoredKeyGroup {
    builtin: BuiltinKeyGroup,
    slot: Option<u8>,
}

const _: () = core::assert!(core::mem::size_of::<StoredKeyGroup>() == 4);
const _: () = core::assert!(core::mem::size_of::<Option<KeyGroupItem>>() == 3);

#[cfg(test)]
impl StoredKeyGroup {
    pub(crate) const fn slot(self) -> Option<u8> {
        self.slot
    }
}

/// Flat pool storing each custom group's items as a `None`-terminated slice.
///
/// Freed interior slots shrink to a single `None` so existing slot indices stay valid,
/// and are reused on the next allocation; freed trailing slots are trimmed immediately.
pub(crate) struct KeyGroupPool<'a> {
    pool: &'a mut [Option<KeyGroupItem>],
    used: usize,
    slots: usize,
}

impl<'a> KeyGroupPool<'a> {
    pub(crate) fn new(pool: &'a mut [Option<KeyGroupItem>]) -> Self {
        Self {
            pool,
            used: 0,
            slots: 0,
        }
    }

    /// Returns `(start, end)` where `pool[start..end]` are `slot`'s items and `pool[end]` is `None`.
    fn slot_bounds(&self, slot: u8) -> Option<(usize, usize)> {
        let target = slot as usize;
        if target >= self.slots {
            return None;
        }
        let mut start = 0usize;
        let mut current = 0usize;
        for (i, entry) in self.pool[..self.used].iter().enumerate() {
            if entry.is_none() {
                if current == target {
                    return Some((start, i));
                }
                current += 1;
                start = i + 1;
            }
        }
        None
    }

    fn slot_slice(&self, slot: u8) -> &[Option<KeyGroupItem>] {
        match self.slot_bounds(slot) {
            Some((start, end)) => &self.pool[start..end],
            None => &[],
        }
    }

    fn trim_trailing_empty_slots(&mut self) {
        while self.slots > 0 && self.used > 0 {
            let last_is_empty = self.used == 1 || self.pool[self.used - 2].is_none();
            if last_is_empty {
                self.used -= 1;
                self.slots -= 1;
            } else {
                break;
            }
        }
    }

    fn set_slot(&mut self, slot: u8, items: &[KeyGroupItem]) -> bool {
        let Some((start, old_end)) = self.slot_bounds(slot) else {
            return false;
        };
        let old_len = old_end - start;
        let new_len = items.len();
        let new_used = self.used - old_len + new_len;
        if new_used > self.pool.len() {
            return false;
        }
        // Shifting from `old_end` moves this slot's `None` terminator and all later slots.
        self.pool.copy_within(old_end..self.used, start + new_len);
        for (dst, &item) in self.pool[start..start + new_len].iter_mut().zip(items) {
            *dst = Some(item);
        }
        self.used = new_used;
        self.trim_trailing_empty_slots();
        true
    }

    fn alloc_slot(&mut self, items: &[KeyGroupItem]) -> Option<u8> {
        // Reuse an empty interior slot (`[None]`) if one exists.
        let mut start = 0usize;
        let mut current = 0usize;
        let mut empty_slot = None;
        for (i, entry) in self.pool[..self.used].iter().enumerate() {
            if entry.is_none() {
                if i == start {
                    empty_slot = Some(current as u8);
                    break;
                }
                current += 1;
                start = i + 1;
            }
        }
        if let Some(slot) = empty_slot {
            return self.set_slot(slot, items).then_some(slot);
        }

        if self.slots > u8::MAX as usize {
            return None;
        }
        let end = self.used + items.len();
        if end + 1 > self.pool.len() {
            return None;
        }
        for (dst, &item) in self.pool[self.used..end].iter_mut().zip(items) {
            *dst = Some(item);
        }
        self.pool[end] = None;
        let slot = self.slots as u8;
        self.slots += 1;
        self.used = end + 1;
        Some(slot)
    }

    /// Stores `group`, returning `None` if the pool is full.
    pub(crate) fn store(&mut self, group: &KeyGroup) -> Option<StoredKeyGroup> {
        let slot = if group.keys.is_empty() {
            None
        } else {
            Some(self.alloc_slot(&group.keys)?)
        };
        Some(StoredKeyGroup {
            builtin: group.builtin,
            slot,
        })
    }

    /// Replaces `current` in place; leaves `current` unchanged and returns `false` if the pool is full.
    pub(crate) fn update(&mut self, current: &mut StoredKeyGroup, new_group: &KeyGroup) -> bool {
        let new_slot = if new_group.keys.is_empty() {
            if let Some(slot) = current.slot {
                self.set_slot(slot, &[]);
            }
            None
        } else if let Some(slot) = current.slot {
            if !self.set_slot(slot, &new_group.keys) {
                return false;
            }
            Some(slot)
        } else {
            let Some(slot) = self.alloc_slot(&new_group.keys) else {
                return false;
            };
            Some(slot)
        };
        *current = StoredKeyGroup {
            builtin: new_group.builtin,
            slot: new_slot,
        };
        true
    }

    pub(crate) fn read(&self, group: StoredKeyGroup) -> KeyGroup {
        let mut keys = heapless::Vec::new();
        if let Some(s) = group.slot {
            for &item in self.slot_slice(s).iter().flatten() {
                if keys.push(item).is_err() {
                    break;
                }
            }
        }
        KeyGroup {
            builtin: group.builtin,
            keys,
        }
    }

    pub(crate) fn matches(&self, group: StoredKeyGroup, action: Action, pos: Option<KeyPos>, hand: Hand) -> bool {
        group.builtin.matches(action, hand)
            || group
                .slot
                .is_some_and(|s| matches_items(self.slot_slice(s).iter().flatten().copied(), action, pos))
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
        let mut buf = [None; 8];
        let mut pool = KeyGroupPool::new(&mut buf);

        let g1 = pool.store(&KeyGroup::from_builtin(BuiltinKeyGroup::ALPHA)).unwrap();
        let g2 = pool.store(&KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE)).unwrap();
        let g3 = pool.store(&KeyGroup::from_builtin(BuiltinKeyGroup::NUMBER)).unwrap();

        assert_eq!(g1.slot(), None);
        assert_eq!(g2.slot(), None);
        assert_eq!(g3.slot(), None);
        assert_eq!(pool.used, 0);
        assert_eq!(pool.slots, 0);
        assert!(pool.matches(g1, Action::Key(KeyCode::Hid(HidKeyCode::A)), None, Hand::Unknown));
        assert!(pool.matches(
            g2,
            Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1)),
            None,
            Hand::Unknown
        ));
        assert!(!pool.matches(g2, Action::Key(KeyCode::Hid(HidKeyCode::A)), None, Hand::Unknown));
    }

    #[test]
    fn pool_splices_grows_shrinks_and_reclaims_slots() {
        let mut buf = [None; 10];
        let mut pool = KeyGroupPool::new(&mut buf);

        let mut g0 = pool
            .store(&KeyGroup::from_parts(BuiltinKeyGroup::EMPTY, &[key(HidKeyCode::A), key(HidKeyCode::S)]).unwrap())
            .unwrap();
        let mut g1 = pool
            .store(
                &KeyGroup::from_parts(
                    BuiltinKeyGroup::MOUSE,
                    &[key(HidKeyCode::LCtrl), KeyGroupItem::Pos(KeyPos { row: 1, col: 0 })],
                )
                .unwrap(),
            )
            .unwrap();

        assert_eq!(g0.slot(), Some(0));
        assert_eq!(g1.slot(), Some(1));
        assert_eq!(pool.used, 6);

        let asdfgj = KeyGroup::from_parts(
            BuiltinKeyGroup::EMPTY,
            &[
                key(HidKeyCode::A),
                key(HidKeyCode::S),
                key(HidKeyCode::D),
                key(HidKeyCode::F),
                key(HidKeyCode::G),
                key(HidKeyCode::J),
            ],
        )
        .unwrap();
        assert!(pool.update(&mut g0, &asdfgj));
        assert_eq!(pool.used, 10);
        assert_eq!(pool.read(g0), asdfgj);
        assert!(pool.matches(g0, Action::Key(KeyCode::Hid(HidKeyCode::J)), None, Hand::Unknown));
        assert!(pool.matches(g1, Action::LayerOn(2), Some(KeyPos { row: 1, col: 0 }), Hand::Unknown));
        assert!(pool.matches(g1, Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)), None, Hand::Unknown));

        let too_big = KeyGroup::from_parts(
            BuiltinKeyGroup::EMPTY,
            &[
                key(HidKeyCode::A),
                key(HidKeyCode::S),
                key(HidKeyCode::D),
                key(HidKeyCode::F),
                key(HidKeyCode::G),
                key(HidKeyCode::J),
                key(HidKeyCode::K),
            ],
        )
        .unwrap();
        assert!(!pool.update(&mut g0, &too_big));
        assert_eq!(pool.read(g0), asdfgj);

        // Clearing an interior slot leaves a single `None` placeholder so slot 1's index stays valid.
        assert!(pool.update(&mut g0, &KeyGroup::from_builtin(BuiltinKeyGroup::ALPHA)));
        assert_eq!(g0.slot(), None);
        assert_eq!(pool.used, 4);
        assert!(pool.matches(g1, Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)), None, Hand::Unknown));

        let mut g2 = pool
            .store(&KeyGroup::from_parts(BuiltinKeyGroup::EMPTY, &[key(HidKeyCode::Z)]).unwrap())
            .unwrap();
        assert_eq!(g2.slot(), Some(0));
        assert_eq!(pool.used, 5);

        assert!(pool.update(&mut g1, &KeyGroup::new()));
        assert_eq!(pool.slots, 1);
        assert_eq!(pool.used, 2);
        assert!(pool.update(&mut g2, &KeyGroup::new()));
        assert_eq!(pool.slots, 0);
        assert_eq!(pool.used, 0);
    }

    #[test]
    fn action_no_is_preserved_as_a_normal_item() {
        let mut buf = [None; 8];
        let mut pool = KeyGroupPool::new(&mut buf);

        let group = KeyGroup::from_parts(
            BuiltinKeyGroup::EMPTY,
            &[KeyGroupItem::Action(Action::No), key(HidKeyCode::A)],
        )
        .unwrap();
        let stored = pool.store(&group).unwrap();
        assert_eq!(pool.read(stored), group);
        assert!(pool.matches(stored, Action::No, None, Hand::Unknown));
        assert!(pool.matches(stored, Action::Key(KeyCode::Hid(HidKeyCode::A)), None, Hand::Unknown));
        assert!(!pool.matches(stored, Action::Key(KeyCode::Hid(HidKeyCode::B)), None, Hand::Unknown));
    }

    #[test]
    fn pool_allows_many_small_groups_bounded_only_by_pool_size() {
        let mut buf = [None; 64];
        let mut pool = KeyGroupPool::new(&mut buf);

        let mut stored = [StoredKeyGroup::default(); 20];
        for (i, slot_out) in stored.iter_mut().enumerate() {
            let group = KeyGroup::from_parts(
                BuiltinKeyGroup::EMPTY,
                &[KeyGroupItem::Pos(KeyPos { row: 0, col: i as u8 })],
            )
            .unwrap();
            *slot_out = pool.store(&group).unwrap();
            assert_eq!(slot_out.slot(), Some(i as u8));
        }
        assert_eq!(pool.slots, 20);
        assert_eq!(pool.used, 40);
        assert!(pool.matches(stored[19], Action::No, Some(KeyPos { row: 0, col: 19 }), Hand::Unknown));
        assert!(!pool.matches(stored[19], Action::No, Some(KeyPos { row: 0, col: 18 }), Hand::Unknown));
    }
}
