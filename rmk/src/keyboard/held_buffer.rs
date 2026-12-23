use embassy_time::Instant;
use rmk_types::action::{Action, KeyAction};
use rmk_types::keycode::HidKeyCode;
use rmk_types::morse::MorsePattern;

use crate::event::{KeyboardEvent, KeyboardEventSource};

/// The buffer of queued events and active morse keys.
#[derive(Debug, Default, Clone)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct HeldBuffer {
    // TODO: Make the buffer size configurable
    pub(crate) keys: heapless::Vec<HeldKey, 16>,
}

impl HeldBuffer {
    /// Create a new held buffer
    pub fn new() -> Self {
        Self {
            keys: heapless::Vec::new(),
        }
    }

    /// Push a new held key into the buffer
    pub fn push(&mut self, key: HeldKey) {
        // The source names the key; a whole `HeldKey` would link its formatter just for this error.
        if let Err(e) = self.keys.push(key) {
            error!("Held buffer overflowed, cannot save: {:?}", e.source);
        }
    }

    /// Index of the active (non-pending) entry for `source`.
    fn source_index(&self, source: KeyboardEventSource) -> Option<usize> {
        self.keys
            .iter()
            .position(|key| key.source == source && !key.state.is_pending())
    }

    pub fn find_source(&self, source: KeyboardEventSource) -> Option<&HeldKey> {
        self.source_index(source).map(|i| &self.keys[i])
    }

    pub fn find_source_mut(&mut self, source: KeyboardEventSource) -> Option<&mut HeldKey> {
        self.source_index(source).map(|i| &mut self.keys[i])
    }

    pub(super) fn remove_source(&mut self, source: KeyboardEventSource) -> Option<HeldKey> {
        self.source_index(source).map(|i| self.keys.remove(i))
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// A pending input can still use the state in effect at its press time.
    pub(super) fn blocks_deadline(&self, deadline: Instant) -> bool {
        self.keys
            .iter()
            .any(|k| k.state.is_undecided() || k.state.is_pending() && k.time < deadline)
    }

    /// Sort keys by event time, keeping the order of entries at the same instant.
    ///
    /// `sort_unstable_by_key` runs this same insertion sort on slices this short, but
    /// still links a full quicksort for every call site.
    pub fn sort_by_press_time(&mut self) {
        for i in 1..self.keys.len() {
            let mut j = i;
            while j > 0 && self.keys[j - 1].seq() > self.keys[j].seq() {
                self.keys.swap(j - 1, j);
                j -= 1;
            }
        }
        // Compact equal-tick order before replay. Fresh input sorts after every observed key.
        for (order, key) in self.keys.iter_mut().enumerate() {
            key.order = order as u8;
        }
    }
}

/// Follow-up repeat window opened when a [`KeyState::Held`] entry is released.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum HeldRepeat {
    None,
    QuickTap,
    AutoShiftPlain,
    AutoShiftShifted,
}

/// The state of an entry in [`HeldBuffer`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum KeyState {
    /// Queued press or release waiting for its turn in press order.
    Queued(bool),

    /// A combo candidate that still needs its partners.
    WaitingCombo,

    /// Plain key held down before the Auto Shift timeout.
    AutoShift(HidKeyCode),

    /// Auto Shift tap finished; kept open during `auto_shift.timeout_ms` for tap-then-hold repeat.
    /// `true` repeats the shifted key (`no_auto_repeat`), `false` repeats the plain key.
    AutoShiftRepeat(bool),

    /// Morse key held down before hold timeout; the pattern excludes the current press.
    Pressed(MorsePattern),

    /// Morse key held past hold timeout while a longer pattern can still follow.
    /// The pattern includes the current hold.
    Holding(MorsePattern),

    /// Morse key released while a longer pattern can still follow.
    /// The pattern includes the released stroke.
    Released(MorsePattern),

    /// Tap already sent; kept open for a quick tap during the quick-tap timeout.
    QuickTap,

    /// Tap already sent; kept open for a quick tap or hold-after-tap until both the gap and
    /// quick-tap timeouts elapse.
    EarlyFired(MorsePattern),

    /// Resolved `action` is pressed and held until release (or `Action::No` while waiting for
    /// release after an Auto Shift timeout tap). `repeat` selects which repeat window opens on
    /// release, unless another key press clears it to [`HeldRepeat::None`].
    Held { action: Action, repeat: HeldRepeat },
    // The Idle state is represented by removal from the HeldBuffer.
}

impl KeyState {
    pub(super) fn is_pending(self) -> bool {
        matches!(self, Self::Queued(_) | Self::WaitingCombo)
    }

    pub(super) fn is_undecided(self) -> bool {
        matches!(
            self,
            Self::AutoShift(_) | Self::Pressed(_) | Self::Holding(_) | Self::Released(_)
        )
    }

    pub(super) fn is_after_tap(self) -> bool {
        matches!(self, Self::QuickTap | Self::EarlyFired(_) | Self::AutoShiftRepeat(_))
    }
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct HeldKey {
    /// Input source that produced this entry.
    pub source: KeyboardEventSource,
    /// Key action bound to `source` (may be re-read on dequeue for [`KeyState::Queued`]).
    pub action: KeyAction,
    /// Current state of the buffered entry.
    pub state: KeyState,
    /// Event time for queued/combo entries, or last transition time for morse entries.
    pub time: Instant,
    /// Re-read a physical press that waited for an earlier decision.
    pub(super) reread_layer: bool,
    /// Tie-breaker preserving arrival order within the same `time` tick.
    pub(super) order: u8,
}

impl HeldKey {
    pub fn new(source: KeyboardEventSource, action: KeyAction, state: KeyState, time: Instant, order: u8) -> Self {
        Self {
            source,
            action,
            state,
            time,
            order,
            reread_layer: false,
        }
    }

    pub(super) fn input(event: KeyboardEvent, action: KeyAction, at: Instant) -> Self {
        Self::new(event.source, action, KeyState::Queued(event.pressed), at, u8::MAX)
    }

    /// Sort key ordering entries by `time`, then `order` within the same tick.
    pub(super) fn seq(&self) -> (Instant, u8) {
        (self.time, self.order)
    }

    pub(super) fn queued_from(&self, source: KeyboardEventSource) -> bool {
        matches!(self.state, KeyState::Queued(_)) && self.source == source
    }
}
