//! The processor for handling LED indicators defined in HID spec, including NumLock, CapsLock, ScrollLock, Compose, and Kana.
use embedded_hal::digital::StatefulOutputPin;
use rmk_macro::processor;
use rmk_types::led_indicator::LedIndicatorType;

use crate::driver::gpio::OutputController;
use crate::event::LedIndicatorEvent;
use crate::state::NotReadyForSystemOff;

#[processor(subscribe = [LedIndicatorEvent])]
pub struct KeyboardIndicatorProcessor<P: StatefulOutputPin> {
    pin: OutputController<P>,
    /// Held for good: an output keeps its level through `system_off`, so a lit
    /// LED would stay on.
    _not_ready: NotReadyForSystemOff,
    indicator: LedIndicatorType,
}

impl<P: StatefulOutputPin> KeyboardIndicatorProcessor<P> {
    pub fn new(pin: P, low_active: bool, lock_name: LedIndicatorType) -> Self {
        Self {
            pin: OutputController::new(pin, low_active),
            _not_ready: NotReadyForSystemOff::forever("KeyboardIndicatorProcessor"),
            indicator: lock_name,
        }
    }

    async fn on_led_indicator_event(&mut self, event: LedIndicatorEvent) {
        let activated = match self.indicator {
            LedIndicatorType::NumLock => event.num_lock(),
            LedIndicatorType::CapsLock => event.caps_lock(),
            LedIndicatorType::ScrollLock => event.scroll_lock(),
            LedIndicatorType::Compose => event.compose(),
            LedIndicatorType::Kana => event.kana(),
        };
        info!("Activating {:?} {}", self.indicator, activated);
        if activated {
            self.pin.activate();
        } else {
            self.pin.deactivate();
        }
    }
}
