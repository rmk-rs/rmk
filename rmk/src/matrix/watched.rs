//! A matrix that keeps the debounce state in RAM and hands it to a [`WatchedMatrixDriver`] while the CPU sleeps.
//! The driver samples the held keys in hardware and wakes the CPU only when a key may have changed,
//! so the CPU doesn't wake every scan interval while keys are held.

use embassy_time::Timer;
use rmk_types::key_position::KeyPos;

use crate::DEBOUNCE_THRESHOLD;
use crate::core_traits::Runnable;
use crate::event::{KeyboardEvent, publish_event_async};

#[cfg(feature = "nrf52840")]
pub mod nrf_ppi;

/// Debounce time in milliseconds, clamped to `u8::MAX` so non-watched `async_matrix` builds still compile;
/// [`WatchedMatrix::new`] rejects values above 255 ms.
const DEBOUNCE_MS: u8 = if DEBOUNCE_THRESHOLD > u8::MAX as u16 {
    u8::MAX
} else {
    DEBOUNCE_THRESHOLD as u8
};

/// Per-key debounce state, indexed by `[col][row]`. `None` is a released key that reads released; any other key
/// needs watching.
pub struct KeyStates<const ROW: usize, const COL: usize>([[Option<WatchedKey>; ROW]; COL]);

impl<const ROW: usize, const COL: usize> KeyStates<ROW, COL> {
    const RELEASED: Self = {
        core::assert!(ROW * COL <= u8::MAX as usize + 1, "a matrix can have at most 256 keys");
        Self([[None; ROW]; COL])
    };

    /// Keys that are held or currently debouncing.
    pub fn needing_watch(&self) -> impl Iterator<Item = (KeyPos, WatchedKey)> + '_ {
        self.0.as_flattened().iter().enumerate().filter_map(|(index, key)| {
            let pos = KeyPos {
                row: (index % ROW) as u8,
                col: (index / ROW) as u8,
            };
            Some((pos, (*key)?))
        })
    }

    /// Debounce one key from a fresh scan reading (matching `DefaultDebouncer`). Returns the new pressed state if
    /// the key changed.
    fn update(&mut self, col: usize, row: usize, active: bool) -> Option<bool> {
        WatchedKey::update(&mut self.0[col][row], active)
    }

    /// Count every active debounce down by `ms`, stopping at zero.
    fn count_down(&mut self, ms: u8) {
        for key in self.0.as_flattened_mut() {
            if let Some(WatchedKey::Pressing(left) | WatchedKey::Releasing(left)) = key {
                *left = left.saturating_sub(ms);
            }
        }
    }

    /// Apply what the driver sampled for a key: `None` if it matches its reported state, or the milliseconds left
    /// until it changes.
    pub fn set_time_left(&mut self, pos: KeyPos, time_left: Option<u8>) {
        let key = &mut self.0[pos.col as usize][pos.row as usize];
        let pressed = key.is_some_and(WatchedKey::pressed);
        *key = match time_left {
            None => pressed.then_some(WatchedKey::Held),
            Some(ms) if pressed => Some(WatchedKey::Releasing(ms)),
            Some(ms) => Some(WatchedKey::Pressing(ms)),
        };
    }
}

/// A key the driver watches: held, or debouncing with milliseconds remaining.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchedKey {
    Held,
    /// Reported released, reads pressed.
    Pressing(u8),
    /// Reported pressed, reads released.
    Releasing(u8),
}

impl WatchedKey {
    /// Reported pressed.
    pub fn pressed(self) -> bool {
        matches!(self, Self::Held | Self::Releasing(_))
    }

    /// Read pressed at the last scan.
    pub fn active(self) -> bool {
        matches!(self, Self::Held | Self::Pressing(_))
    }

    /// Advance debounce on a new reading: a completed debounce commits only if the reading still differs from the
    /// reported state.
    fn update(key: &mut Option<Self>, active: bool) -> Option<bool> {
        let pressed = key.is_some_and(Self::pressed);
        if active == pressed {
            *key = pressed.then_some(Self::Held);
            return None;
        }
        match *key {
            Some(Self::Pressing(0) | Self::Releasing(0)) => {
                *key = active.then_some(Self::Held);
                Some(active)
            }
            Some(Self::Pressing(_) | Self::Releasing(_)) => None,
            _ => {
                *key = Some(if pressed {
                    Self::Releasing(DEBOUNCE_MS)
                } else {
                    Self::Pressing(DEBOUNCE_MS)
                });
                None
            }
        }
    }
}

/// The hardware can't watch all the keys together.
#[derive(Debug)]
pub struct WatcherFull;

/// Drives the matrix pins: scans the keys and sleeps until one may have changed, while the hardware keeps
/// debouncing the held keys.
pub trait WatchedMatrixDriver<const ROW: usize, const COL: usize> {
    /// Read which keys are active, by `[col][row]`.
    fn scan(&mut self) -> [[bool; ROW]; COL];

    /// Sleep until any key is pressed, or until a key [`KeyStates::needing_watch`] may have changed while the
    /// hardware watched it. Then [`KeyStates::set_time_left`] for each watched key: the matrix alone changes the
    /// reported state. Fails before it sleeps if the hardware can't watch the keys together.
    async fn watch(&mut self, keys: &mut KeyStates<ROW, COL>) -> Result<(), WatcherFull>;
}

/// Hardware-watched keyboard matrix that delegates sleeping and held-key sampling to a [`WatchedMatrixDriver`].
pub struct WatchedMatrix<
    D,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize = 0,
    const COL_OFFSET: usize = 0,
> {
    driver: D,
    keys: KeyStates<ROW, COL>,
}

impl<
    D: WatchedMatrixDriver<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> WatchedMatrix<D, ROW, COL, ROW_OFFSET, COL_OFFSET>
{
    pub fn new(driver: D) -> Self {
        const {
            core::assert!(
                DEBOUNCE_THRESHOLD <= u8::MAX as u16,
                "the debounce time must be at most 255 ms"
            );
        }
        Self {
            driver,
            keys: KeyStates::RELEASED,
        }
    }
}

impl<
    D: WatchedMatrixDriver<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> Runnable for WatchedMatrix<D, ROW, COL, ROW_OFFSET, COL_OFFSET>
{
    async fn run(&mut self) -> ! {
        loop {
            // Debounce every key on its new reading and report the keys that changed.
            let active = self.driver.scan();
            for (col, col_active) in active.iter().enumerate() {
                for (row, &is_active) in col_active.iter().enumerate() {
                    if let Some(pressed) = self.keys.update(col, row, is_active) {
                        let (row, col) = (row + ROW_OFFSET, col + COL_OFFSET);
                        publish_event_async(KeyboardEvent::key(row as u8, col as u8, pressed)).await;
                    }
                }
            }
            if self.driver.watch(&mut self.keys).await.is_ok() {
                continue;
            }
            // Poll the keys the hardware can't watch. The time left counts whole milliseconds. Counting the
            // least time slept only delays a debounce, it never ends one early.
            Timer::after_millis(1).await;
            self.keys.count_down(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POS: KeyPos = KeyPos { row: 1, col: 0 };

    fn update(keys: &mut KeyStates<2, 2>, active: bool) -> Option<bool> {
        keys.update(POS.col as usize, POS.row as usize, active)
    }

    #[test]
    fn debounce_that_ran_out_changes_the_key_only_if_it_still_reads_changed() {
        let mut keys = KeyStates::<2, 2>::RELEASED;
        assert_eq!(update(&mut keys, true), None);
        assert_eq!(
            keys.needing_watch().next(),
            Some((POS, WatchedKey::Pressing(DEBOUNCE_MS)))
        );
        keys.count_down(DEBOUNCE_MS);
        // A glitch whose reading went back by the end of the debounce isn't a press.
        assert_eq!(update(&mut keys, false), None);
        assert_eq!(keys.needing_watch().next(), None);
        update(&mut keys, true);
        keys.count_down(DEBOUNCE_MS - 1);
        assert_eq!(update(&mut keys, true), None);
        keys.count_down(1);
        assert_eq!(update(&mut keys, true), Some(true));
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
    }

    #[test]
    fn reading_the_reported_state_again_ends_the_debounce() {
        let mut keys = KeyStates::<2, 2>::RELEASED;
        update(&mut keys, true);
        keys.count_down(DEBOUNCE_MS);
        update(&mut keys, true);
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
        update(&mut keys, false);
        assert_eq!(
            keys.needing_watch().next(),
            Some((POS, WatchedKey::Releasing(DEBOUNCE_MS)))
        );
        assert_eq!(update(&mut keys, true), None);
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
        update(&mut keys, false);
        keys.count_down(DEBOUNCE_MS);
        assert_eq!(update(&mut keys, false), Some(false));
        assert_eq!(keys.needing_watch().next(), None);
    }

    #[test]
    fn needing_watch_reports_the_position_of_each_key() {
        let mut keys = KeyStates::<4, 3>::RELEASED;
        keys.0[2][1] = Some(WatchedKey::Held);
        assert_eq!(
            keys.needing_watch().next(),
            Some((KeyPos { row: 1, col: 2 }, WatchedKey::Held))
        );
    }

    #[test]
    fn time_left_from_the_watcher_keeps_the_reported_state() {
        let mut keys = KeyStates::<2, 2>::RELEASED;
        update(&mut keys, true);
        keys.count_down(DEBOUNCE_MS);
        update(&mut keys, true);
        keys.set_time_left(POS, Some(5));
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Releasing(5))));
        keys.set_time_left(POS, None);
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
    }
}
