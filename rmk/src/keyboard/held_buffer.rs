use embassy_time::Instant;
use rmk_types::action::{Action, KeyAction};
use rmk_types::morse::MorsePattern;

use crate::event::KeyboardEventSource;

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

    /// Input that is queued or waiting for a combo isn't held yet.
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

/// The state of an entry in [`HeldBuffer`].
///
/// Kept free of `Instant` fields (4 bytes, align 2) so [`HeldKey`] stays 24 bytes;
/// deadlines are derived from `HeldKey::time` in `Keyboard::key_deadline`.
/// `QuickTap` and `EarlyFired` stay separate variants because adding a `bool` next to
/// `MorsePattern` would widen this enum to 6 bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum KeyState {
    /// Queued input waiting to be processed in `(time, order)` order.
    /// When `reread_layer` is true, a physical press re-reads the active layer on dequeue;
    /// otherwise it keeps the press-time `action`.
    Queued { pressed: bool, reread_layer: bool },

    /// Candidate combo press waiting for partner keys or combo timeout.
    /// `reread_layer` carries over to `Queued` if the combo does not fire.
    WaitingCombo { reread_layer: bool },

    /// Morse key held down before hold timeout; the pattern excludes the current press.
    Pressed(MorsePattern),

    /// Morse key held past hold timeout while a longer pattern can still follow.
    /// The pattern includes the current hold.
    Holding(MorsePattern),

    /// Morse key released while a longer pattern can still follow.
    /// Its last press time lives in `Keyboard::released_prior_press`.
    Released(MorsePattern),

    /// Tap already sent; kept only for a quick-tap window (`quick_tap_timeout_ms`).
    QuickTap(MorsePattern),

    /// Tap already sent; kept for quick-tap or hold-after-tap (`gap_timeout_ms.max(quick_tap_timeout_ms)`).
    EarlyFired(MorsePattern),

    /// Resolved action is pressed and held until release. If `is_tap`, release may open `EarlyFired(TAP)`.
    Held { action: Action, is_tap: bool },
    // The Idle state is represented by removal from the HeldBuffer.
}

impl KeyState {
    pub(super) fn is_pending(self) -> bool {
        matches!(self, Self::Queued { .. } | Self::WaitingCombo { .. })
    }

    pub(super) fn is_undecided(self) -> bool {
        matches!(self, Self::Pressed(_) | Self::Holding(_) | Self::Released(_))
    }

    pub(super) fn is_after_tap(self) -> bool {
        matches!(self, Self::QuickTap(_) | Self::EarlyFired(_))
    }
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct HeldKey {
    pub source: KeyboardEventSource,
    pub action: KeyAction,
    /// Current state of the buffered entry.
    pub state: KeyState,
    /// Event time for queued/combo entries, or last transition time for morse entries.
    pub time: Instant,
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
        }
    }

    pub(super) fn seq(&self) -> (Instant, u8) {
        (self.time, self.order)
    }

    pub(super) fn queued_from(&self, source: KeyboardEventSource) -> bool {
        matches!(self.state, KeyState::Queued { .. }) && self.source == source
    }
}
