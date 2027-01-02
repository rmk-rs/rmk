//! A matrix that sleeps through scans whose readings wouldn't change. A [`WatchedMatrixDriver`] wakes the CPU when
//! a key may read differently from the last scan or a debounce runs out, so the CPU doesn't wake every scan
//! interval while keys are held. Between wakes every reading is unchanged, so the time slept counts as debounce
//! time, as if the matrix had polled.

use embassy_time::{Duration, Instant, Timer};
use rmk_types::key_position::KeyPos;

use crate::core_traits::Runnable;
use crate::event::{KeyboardEvent, publish_event_async};
use crate::{DEBOUNCE_THRESHOLD, MATRIX_SCAN_INTERVAL_US};

#[cfg(feature = "nrf52840")]
pub mod nrf_pwm;

/// One key's debounce state.
#[derive(Clone, Copy)]
struct Key {
    /// The state reported to the keyboard.
    pressed: bool,
    /// The reading of the last scan.
    active: bool,
    /// Milliseconds left of a running debounce.
    left: Option<u16>,
}

/// Per-key debounce state, indexed by `[col][row]`.
pub struct KeyStates<const ROW: usize, const COL: usize> {
    keys: [[Key; ROW]; COL],
    /// Debounce like `FastDebouncer` instead of `DefaultDebouncer`.
    fast: bool,
}

impl<const ROW: usize, const COL: usize> KeyStates<ROW, COL> {
    const fn released(fast: bool) -> Self {
        core::assert!(ROW * COL <= u8::MAX as usize + 1, "a matrix can have at most 256 keys");
        let key = Key {
            pressed: false,
            active: false,
            left: None,
        };
        Self {
            keys: [[key; ROW]; COL],
            fast,
        }
    }

    /// Keys that read pressed or are debouncing. A released key that reads released needs no watching.
    pub fn needing_watch(&self) -> impl Iterator<Item = (KeyPos, WatchedKey)> + '_ {
        self.keys.as_flattened().iter().enumerate().filter_map(|(index, key)| {
            let pos = KeyPos {
                row: (index % ROW) as u8,
                col: (index / ROW) as u8,
            };
            let watched = match (key.left, key.active) {
                (Some(left), true) => WatchedKey::Pressing(left),
                (Some(left), false) => WatchedKey::Releasing(left),
                (None, true) => WatchedKey::Held,
                (None, false) => return None,
            };
            Some((pos, watched))
        })
    }

    /// Debounce one key from a fresh scan reading. Returns the new pressed state if the key changed.
    fn update(&mut self, col: usize, row: usize, active: bool) -> Option<bool> {
        let fast = self.fast;
        let key = &mut self.keys[col][row];
        key.active = active;
        if fast {
            // Matching `FastDebouncer`: a change is reported at once, and then the key is deaf for the debounce time.
            match key.left {
                Some(1..) => return None,
                Some(0) => key.left = None,
                None => {}
            }
            if active == key.pressed {
                return None;
            }
            key.pressed = active;
            // `FastDebouncer` ends the debounce when more than the threshold has elapsed.
            key.left = Some(DEBOUNCE_THRESHOLD.saturating_add(1));
            return Some(active);
        }
        // Matching `DefaultDebouncer`: a debounce that ran out commits only if the reading still differs from the
        // reported state.
        if active == key.pressed {
            key.left = None;
            return None;
        }
        match key.left {
            Some(0) => {
                key.pressed = active;
                key.left = None;
                Some(active)
            }
            Some(_) => None,
            None => {
                key.left = Some(DEBOUNCE_THRESHOLD);
                None
            }
        }
    }

    /// Count every active debounce down by `ms`, stopping at zero.
    fn count_down(&mut self, ms: u16) {
        for key in self.keys.as_flattened_mut() {
            if let Some(left) = &mut key.left {
                *left = left.saturating_sub(ms);
            }
        }
    }
}

/// A key the driver watches, by its reading at the last scan: held, or debouncing with milliseconds remaining.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchedKey {
    /// Reads pressed, no debounce running.
    Held,
    /// Reads pressed while a debounce runs.
    Pressing(u16),
    /// Reads released while a debounce runs.
    Releasing(u16),
}

impl WatchedKey {
    /// Read pressed at the last scan.
    pub fn active(self) -> bool {
        matches!(self, Self::Held | Self::Pressing(_))
    }

    /// Milliseconds until the key's debounce runs out.
    pub fn debounce_left(self) -> Option<u16> {
        match self {
            Self::Held => None,
            Self::Pressing(left) | Self::Releasing(left) => Some(left),
        }
    }
}

/// The hardware can't watch all the keys together.
#[derive(Debug)]
pub struct WatcherFull;

/// Drives the matrix pins: scans the keys and sleeps until one may read differently.
pub trait WatchedMatrixDriver<const ROW: usize, const COL: usize> {
    /// Read which keys are active, by `[col][row]`.
    fn scan(&mut self) -> [[bool; ROW]; COL];

    /// Sleep until a key may read differently from the last [`scan`](Self::scan), or a debounce of a key
    /// [`KeyStates::needing_watch`] runs out. Waking too early is fine; waking later than a scan interval after a
    /// change isn't. Fails before it sleeps if the hardware can't watch the keys together.
    async fn watch(&mut self, keys: &KeyStates<ROW, COL>) -> Result<(), WatcherFull>;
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
    /// A matrix that debounces like `DefaultDebouncer`.
    pub fn new(driver: D) -> Self {
        Self {
            driver,
            keys: KeyStates::released(false),
        }
    }

    /// A matrix that debounces like `FastDebouncer`: a change is reported at once.
    pub fn new_fast(driver: D) -> Self {
        Self {
            driver,
            keys: KeyStates::released(true),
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
        let mut counted_at = Instant::now();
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
            // Let the other tasks take the events before the watch is set up. The executor first polls the task that
            // was woken last, which is this one after a single yield.
            for _ in 0..2 {
                embassy_futures::yield_now().await;
            }
            if self.driver.watch(&self.keys).await.is_err() {
                // Poll the keys the hardware can't watch.
                Timer::after_micros(MATRIX_SCAN_INTERVAL_US.into()).await;
            }
            // Count whole milliseconds and carry the rest, so wakes less than 1 ms apart still add up.
            let ms = counted_at.elapsed().as_millis();
            counted_at += Duration::from_millis(ms);
            self.keys.count_down(ms.min(u16::MAX.into()) as u16);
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
        let mut keys = KeyStates::<2, 2>::released(false);
        assert_eq!(update(&mut keys, true), None);
        assert_eq!(
            keys.needing_watch().next(),
            Some((POS, WatchedKey::Pressing(DEBOUNCE_THRESHOLD)))
        );
        keys.count_down(DEBOUNCE_THRESHOLD);
        // A glitch whose reading went back by the end of the debounce isn't a press.
        assert_eq!(update(&mut keys, false), None);
        assert_eq!(keys.needing_watch().next(), None);
        update(&mut keys, true);
        keys.count_down(DEBOUNCE_THRESHOLD - 1);
        assert_eq!(update(&mut keys, true), None);
        keys.count_down(1);
        assert_eq!(update(&mut keys, true), Some(true));
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
    }

    #[test]
    fn reading_the_reported_state_again_ends_the_debounce() {
        let mut keys = KeyStates::<2, 2>::released(false);
        update(&mut keys, true);
        keys.count_down(DEBOUNCE_THRESHOLD);
        update(&mut keys, true);
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
        update(&mut keys, false);
        assert_eq!(
            keys.needing_watch().next(),
            Some((POS, WatchedKey::Releasing(DEBOUNCE_THRESHOLD)))
        );
        assert_eq!(update(&mut keys, true), None);
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
        update(&mut keys, false);
        keys.count_down(DEBOUNCE_THRESHOLD);
        assert_eq!(update(&mut keys, false), Some(false));
        assert_eq!(keys.needing_watch().next(), None);
    }

    #[test]
    fn fast_debounce_reports_a_change_at_once_and_then_ignores_the_key() {
        let mut keys = KeyStates::<2, 2>::released(true);
        assert_eq!(update(&mut keys, true), Some(true));
        // Bounces during the debounce change nothing, but the driver still learns the reading.
        assert_eq!(update(&mut keys, false), None);
        assert_eq!(
            keys.needing_watch().next(),
            Some((POS, WatchedKey::Releasing(DEBOUNCE_THRESHOLD + 1)))
        );
        keys.count_down(DEBOUNCE_THRESHOLD);
        assert_eq!(update(&mut keys, true), None);
        keys.count_down(1);
        // The debounce ran out on the reported state: the key is simply held.
        assert_eq!(update(&mut keys, true), None);
        assert_eq!(keys.needing_watch().next(), Some((POS, WatchedKey::Held)));
        assert_eq!(update(&mut keys, false), Some(false));
        keys.count_down(DEBOUNCE_THRESHOLD + 1);
        // A reading that differs when the debounce runs out is the next change.
        assert_eq!(update(&mut keys, true), Some(true));
    }

    #[test]
    fn needing_watch_reports_the_position_of_each_key() {
        let mut keys = KeyStates::<4, 3>::released(false);
        keys.keys[2][1].active = true;
        assert_eq!(
            keys.needing_watch().next(),
            Some((KeyPos { row: 1, col: 2 }, WatchedKey::Held))
        );
    }
}
