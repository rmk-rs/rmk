use embassy_time::{Duration, Timer};
use esp_hal::Async;
use esp_hal::analog::adc::{Adc, AdcCalLine, AdcChannel, AdcPin};
use esp_hal::peripherals::ADC1;
use rmk_macro::input_device;

use crate::event::BatteryAdcEvent;

/// Samples a calibrated battery channel on ADC1.
///
/// Publishes ADC input millivolts; the battery processor applies the divider ratio.
#[input_device(publish = BatteryAdcEvent)]
pub struct Esp32BatteryAdc<'d, P: AdcChannel> {
    adc: Adc<'d, ADC1<'d>, Async>,
    pin: AdcPin<P, ADC1<'d>, AdcCalLine<ADC1<'d>>>,
    interval: Duration,
}

impl<'d, P: AdcChannel> Esp32BatteryAdc<'d, P> {
    /// Creates an input device that waits `interval` before each reading.
    ///
    /// # Panics
    ///
    /// Panics if `interval` is zero.
    pub fn new(
        adc: Adc<'d, ADC1<'d>, Async>,
        pin: AdcPin<P, ADC1<'d>, AdcCalLine<ADC1<'d>>>,
        interval: Duration,
    ) -> Self {
        assert!(interval.as_ticks() > 0, "battery ADC interval must be nonzero");
        Self { adc, pin, interval }
    }

    async fn read_battery_adc_event(&mut self) -> BatteryAdcEvent {
        loop {
            Timer::after(self.interval).await;
            match self.adc.read_oneshot(&mut self.pin).await {
                Ok(input_mv) => return BatteryAdcEvent(input_mv),
                Err(_) => warn!("Battery ADC read failed"),
            }
        }
    }
}
