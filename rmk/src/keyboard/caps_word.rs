use embassy_time::{Duration, Instant};
use rmk_types::keycode::HidKeyCode;

/// State machine for Caps Word.
#[derive(Debug, Default)]
pub(crate) enum CapsWordState {
    /// Caps Word is activated (but may have timed out thus becoming inactive).
    Activated {
        /// Time since last key press.
        timer: Instant,
        /// Whether the current key should be shifted.
        shift_current: bool,
    },
    /// Caps Word is deactivated.
    #[default]
    Deactivated,
}

impl CapsWordState {
    /// Caps Word timeout duration.
    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Activate Caps Word.
    pub(crate) fn activate(&mut self) {
        *self = CapsWordState::Activated {
            timer: Instant::now(),
            shift_current: false,
        };
    }

    /// Deactivate Caps Word.
    pub(crate) fn deactivate(&mut self) {
        *self = CapsWordState::Deactivated;
    }

    /// Toggle Caps Word.
    pub(crate) fn toggle(&mut self) {
        if self.is_active() {
            self.deactivate();
        } else {
            self.activate();
        }
    }

    /// Return whether Caps Word is active (and has not timed out).
    pub(crate) fn is_active(&self) -> bool {
        if let CapsWordState::Activated { timer, .. } = self {
            timer.elapsed() < Self::TIMEOUT
        } else {
            false
        }
    }

    /// Return whether the current key pressed is to be shifted.
    pub(crate) fn is_shift_current(&self) -> bool {
        if let CapsWordState::Activated { shift_current, .. } = self {
            *shift_current
        } else {
            false
        }
    }

    /// Check whether to shift the given key, and update the state accordingly.
    ///
    /// Note that this function does not check the CapsWord key itself.
    pub(crate) fn check(&mut self, key: HidKeyCode) {
        if let CapsWordState::Activated { timer, shift_current } = self {
            if key.is_caps_word_continue_key() && timer.elapsed() < Self::TIMEOUT {
                *timer = Instant::now();
                *shift_current = key.is_caps_word_shifted_key();
            } else {
                self.deactivate();
            }
        }
    }
}
