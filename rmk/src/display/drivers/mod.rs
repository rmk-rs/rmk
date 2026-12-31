//! Built-in [`DisplayDriver`](super::DisplayDriver) implementations.

#[cfg(feature = "lcd_async")]
pub mod lcd_async;
#[cfg(feature = "oled_async")]
mod oled_async;
#[cfg(any(feature = "oled_async", feature = "ssd1306"))]
pub mod oled_i2c;
#[cfg(feature = "ssd1306")]
mod ssd1306;
