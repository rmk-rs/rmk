//! Compact in-RAM storage for [`KeyGroup`]s backed by a single shared pool.

use rmk_types::action::Action;
#[cfg(feature = "rynk")]
use rmk_types::key_group::KeyGroupPoolUsage;
use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem, matches_items};
use rmk_types::key_position::{Hand, KeyPos};

/// Runtime [`KeyGroup`] handle into the shared pool; `slot == None` for built-in-only groups.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct KeyGroupHandle {
    builtin: BuiltinKeyGroup,
    slot: Option<u8>,
}

impl KeyGroupHandle {
    pub(crate) const EMPTY: Self = Self {
        builtin: BuiltinKeyGroup::EMPTY,
        slot: None,
    };
}

/// Flat pool storing each custom group's items as a `None`-terminated slice.
///
/// Freed interior slots shrink to a single `None` so existing slot indices stay valid,
/// and are reused on the next allocation; freed trailing slots are trimmed immediately.
pub(crate) struct KeyGroupPool<'a> {
    pool: &'a mut [Option<KeyGroupItem>],
}

impl<'a> KeyGroupPool<'a> {
    pub(crate) fn new(pool: &'a mut [Option<KeyGroupItem>]) -> Self {
        Self { pool }
    }

    fn used_len(&self) -> usize {
        // Interior empty slots can also produce consecutive `None` entries.
        self.pool.iter().rposition(Option::is_some).map_or(0, |last| last + 2)
    }

    /// Returns `(start, end)` within `pool[..limit]` where `pool[start..end]` are `slot`'s items
    /// and `pool[end]` is `None`.
    fn slot_bounds(&self, slot: u8, limit: usize) -> Option<(usize, usize)> {
        let target = slot as usize;
        let mut start = 0usize;
        let mut current = 0usize;
        for (i, entry) in self.pool[..limit].iter().enumerate() {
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
        // Unused trailing entries are all `None` (empty slices), so reads can scan forward
        // without calling `used_len()`.
        match self.slot_bounds(slot, self.pool.len()) {
            Some((start, end)) => &self.pool[start..end],
            None => &[],
        }
    }

    fn set_slot(&mut self, slot: u8, items: &[KeyGroupItem]) -> bool {
        let used = self.used_len();
        let Some((start, old_end)) = self.slot_bounds(slot, used) else {
            return false;
        };
        let old_len = old_end - start;
        let new_len = items.len();
        let new_used = used - old_len + new_len;
        if new_used > self.pool.len() {
            return false;
        }
        // Shifting from `old_end` moves this slot's `None` terminator and all later slots.
        self.pool.copy_within(old_end..used, start + new_len);
        for (dst, &item) in self.pool[start..start + new_len].iter_mut().zip(items) {
            *dst = Some(item);
        }
        if new_used < used {
            self.pool[new_used..used].fill(None);
        }
        true
    }

    fn alloc_slot(&mut self, items: &[KeyGroupItem]) -> Option<u8> {
        // Reuse an empty interior slot (`[None]`) if one exists.
        let used = self.used_len();
        let mut slot = 0u8;
        for group in self.pool[..used].split_inclusive(Option::is_none) {
            if group.len() == 1 {
                return self.set_slot(slot, items).then_some(slot);
            }
            slot = slot.checked_add(1)?;
        }

        let end = used + items.len();
        if end + 1 > self.pool.len() {
            return None;
        }
        for (dst, &item) in self.pool[used..end].iter_mut().zip(items) {
            *dst = Some(item);
        }
        self.pool[end] = None;
        Some(slot)
    }

    /// Stores `group`; if the pool is full, keeps only its built-in groups.
    pub(crate) fn store(&mut self, group: &KeyGroup) -> KeyGroupHandle {
        let slot = if group.keys.is_empty() {
            None
        } else {
            let slot = self.alloc_slot(&group.keys);
            if slot.is_none() {
                warn!("Key group pool exhausted; custom key group items dropped");
            }
            slot
        };
        KeyGroupHandle {
            builtin: group.builtin,
            slot,
        }
    }

    /// Replaces `current` in place; leaves `current` unchanged and returns `false` if the pool is full.
    pub(crate) fn update(&mut self, current: &mut KeyGroupHandle, new_group: &KeyGroup) -> bool {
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
        *current = KeyGroupHandle {
            builtin: new_group.builtin,
            slot: new_slot,
        };
        true
    }

    /// Entries in use and the single-entry slots [`Self::alloc_slot`] reuses.
    #[cfg(feature = "rynk")]
    pub(crate) fn usage(&self) -> KeyGroupPoolUsage {
        let used = self.used_len();
        let reusable = self.pool[..used]
            .split_inclusive(Option::is_none)
            .filter(|group| group.len() == 1)
            .count();
        KeyGroupPoolUsage {
            used: used as u16,
            reusable: reusable as u16,
        }
    }

    pub(crate) fn read(&self, handle: KeyGroupHandle) -> KeyGroup {
        let items = handle.slot.map_or(&[][..], |s| self.slot_slice(s));
        KeyGroup {
            builtin: handle.builtin,
            keys: items.iter().flatten().copied().collect(),
        }
    }

    pub(crate) fn matches(
        &self,
        handle: KeyGroupHandle,
        action: Option<Action>,
        pos: Option<KeyPos>,
        hand: Hand,
    ) -> bool {
        handle.builtin.matches_hand(hand)
            || action.is_some_and(|a| handle.builtin.matches_action(a))
            || handle
                .slot
                .is_some_and(|s| matches_items(self.slot_slice(s).iter().flatten().copied(), action, pos))
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::keycode::{HidKeyCode, KeyCode};

    use super::*;

    impl KeyGroupHandle {
        const fn slot(self) -> Option<u8> {
            self.slot
        }
    }

    fn key(hid: HidKeyCode) -> KeyGroupItem {
        KeyGroupItem::Action(Action::Key(KeyCode::Hid(hid)))
    }

    #[test]
    fn builtin_only_groups_consume_zero_pool_entries() {
        let mut buf = [None; 8];
        let mut pool = KeyGroupPool::new(&mut buf);

        let g1 = pool.store(&KeyGroup::from_builtin(BuiltinKeyGroup::ALPHA));
        let g2 = pool.store(&KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE));
        let g3 = pool.store(&KeyGroup::from_builtin(BuiltinKeyGroup::NUMBER));

        assert_eq!(g1.slot(), None);
        assert_eq!(g2.slot(), None);
        assert_eq!(g3.slot(), None);
        assert_eq!(pool.used_len(), 0);
        assert!(pool.matches(g1, Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));
        assert!(pool.matches(
            g2,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1))),
            None,
            Hand::Unknown
        ));
        assert!(!pool.matches(g2, Some(Action::Key(KeyCode::Hid(HidKeyCode::A))), None, Hand::Unknown));
    }

    #[test]
    fn store_keeps_builtin_groups_when_pool_is_full() {
        let mut buf = [None; 2];
        let mut pool = KeyGroupPool::new(&mut buf);

        let group = KeyGroup::from_array(BuiltinKeyGroup::MOUSE, [key(HidKeyCode::A), key(HidKeyCode::S)]);
        let handle = pool.store(&group);
        assert_eq!(handle.slot(), None);
        assert!(pool.matches(
            handle,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1))),
            None,
            Hand::Unknown
        ));
        assert!(!pool.matches(
            handle,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::A))),
            None,
            Hand::Unknown
        ));
    }

    #[test]
    fn pool_splices_grows_shrinks_and_reclaims_slots() {
        let mut buf = [None; 10];
        let mut pool = KeyGroupPool::new(&mut buf);

        let mut g0 = pool.store(&KeyGroup::from_array(
            BuiltinKeyGroup::EMPTY,
            [key(HidKeyCode::A), key(HidKeyCode::S)],
        ));
        let mut g1 = pool.store(&KeyGroup::from_array(
            BuiltinKeyGroup::MOUSE,
            [key(HidKeyCode::LCtrl), KeyGroupItem::Pos(KeyPos { row: 1, col: 0 })],
        ));

        assert_eq!(g0.slot(), Some(0));
        assert_eq!(g1.slot(), Some(1));
        assert_eq!(pool.used_len(), 6);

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
        assert!(pool.update(&mut g0, &asdfgj));
        assert_eq!(pool.used_len(), 10);
        assert_eq!(pool.read(g0), asdfgj);
        assert!(pool.matches(g0, Some(Action::Key(KeyCode::Hid(HidKeyCode::J))), None, Hand::Unknown));
        assert!(pool.matches(g1, None, Some(KeyPos { row: 1, col: 0 }), Hand::Unknown));
        assert!(pool.matches(
            g1,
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
        assert!(!pool.update(&mut g0, &too_big));
        assert_eq!(pool.read(g0), asdfgj);

        // Clearing an interior slot leaves a single `None` placeholder so slot 1's index stays valid.
        assert!(pool.update(&mut g0, &KeyGroup::from_builtin(BuiltinKeyGroup::ALPHA)));
        assert_eq!(g0.slot(), None);
        assert_eq!(pool.used_len(), 4);
        assert!(pool.matches(
            g1,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
            None,
            Hand::Unknown
        ));

        let mut g2 = pool.store(&KeyGroup::from_array(BuiltinKeyGroup::EMPTY, [key(HidKeyCode::Z)]));
        assert_eq!(g2.slot(), Some(0));
        assert_eq!(pool.used_len(), 5);

        assert!(pool.update(&mut g1, &KeyGroup::new()));
        assert_eq!(pool.used_len(), 2);
        assert!(pool.update(&mut g2, &KeyGroup::new()));
        assert_eq!(pool.used_len(), 0);
    }

    #[test]
    fn action_no_is_preserved_as_a_normal_item() {
        let mut buf = [None; 8];
        let mut pool = KeyGroupPool::new(&mut buf);

        let group = KeyGroup::from_array(
            BuiltinKeyGroup::EMPTY,
            [KeyGroupItem::Action(Action::No), key(HidKeyCode::A)],
        );
        let handle = pool.store(&group);
        assert_eq!(pool.read(handle), group);
        assert!(pool.matches(handle, Some(Action::No), None, Hand::Unknown));
        assert!(!pool.matches(handle, None, Some(KeyPos { row: 0, col: 0 }), Hand::Unknown));
        assert!(pool.matches(
            handle,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::A))),
            None,
            Hand::Unknown
        ));
        assert!(!pool.matches(
            handle,
            Some(Action::Key(KeyCode::Hid(HidKeyCode::B))),
            None,
            Hand::Unknown
        ));
    }

    #[test]
    fn pool_allows_many_small_groups_bounded_only_by_pool_size() {
        let mut buf = [None; 64];
        let mut pool = KeyGroupPool::new(&mut buf);

        let mut handles = [KeyGroupHandle::default(); 20];
        for (i, slot_out) in handles.iter_mut().enumerate() {
            let group = KeyGroup::from_array(
                BuiltinKeyGroup::EMPTY,
                [KeyGroupItem::Pos(KeyPos { row: 0, col: i as u8 })],
            );
            *slot_out = pool.store(&group);
            assert_eq!(slot_out.slot(), Some(i as u8));
        }
        assert_eq!(pool.used_len(), 40);
        assert!(pool.matches(handles[19], None, Some(KeyPos { row: 0, col: 19 }), Hand::Unknown));
        assert!(!pool.matches(handles[19], None, Some(KeyPos { row: 0, col: 18 }), Hand::Unknown));
    }

    #[test]
    fn out_of_range_slot_reads_empty_and_cannot_be_set() {
        let mut buf = [None; 8];
        let mut pool = KeyGroupPool::new(&mut buf);

        let g0 = pool.store(&KeyGroup::from_array(BuiltinKeyGroup::EMPTY, [key(HidKeyCode::A)]));
        assert_eq!(g0.slot(), Some(0));

        // Slots 1 and 2 fall in the unused `None` tail; slot 20 is past the buffer end.
        for bad_slot in [1u8, 2, 20] {
            let stale = KeyGroupHandle {
                builtin: BuiltinKeyGroup::EMPTY,
                slot: Some(bad_slot),
            };
            assert_eq!(pool.read(stale), KeyGroup::new());
            assert!(!pool.matches(
                stale,
                Some(Action::Key(KeyCode::Hid(HidKeyCode::A))),
                None,
                Hand::Unknown
            ));
            assert!(!pool.set_slot(bad_slot, &[key(HidKeyCode::B)]));
        }
        assert_eq!(pool.used_len(), 2);
    }
}
