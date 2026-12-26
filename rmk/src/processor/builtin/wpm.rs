//! WPM (Words Per Minute) processor for RMK
use rmk_macro::processor;

use crate::event::{KeyboardEvent, KeyboardEventSource, WpmEvent, publish_event};

const CHARS_PER_WORD: u8 = 5;
const SAMPLES: u8 = 5;

/// Processor to estimate typing speed in words per minute (WPM)
#[processor(subscribe = [KeyboardEvent], poll_interval = 1000)]
pub struct WpmProcessor {
    keys_pressed: u8,
    wpm: u16,
    update_count: u8,
}

impl Default for WpmProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl WpmProcessor {
    pub fn new() -> Self {
        Self {
            keys_pressed: 0,
            wpm: 0,
            update_count: 0,
        }
    }

    async fn on_keyboard_event(&mut self, event: KeyboardEvent) {
        if !event.pressed && !matches!(event.source, KeyboardEventSource::TempLayer(_)) {
            self.keys_pressed += 1
        }
    }

    async fn poll(&mut self) {
        self.update_count = SAMPLES.min(self.update_count + 1);

        let instant_wpm = self.keys_pressed as u16 * 60 / CHARS_PER_WORD as u16;

        let avg_wpm = if instant_wpm > 0 {
            (self.wpm * (self.update_count - 1) as u16 + instant_wpm) / self.update_count as u16
        } else {
            self.update_count = 0;
            0
        };

        if avg_wpm != self.wpm {
            self.wpm = avg_wpm;
            publish_event(WpmEvent::new(self.wpm));
        }

        self.keys_pressed = 0;
    }
}
