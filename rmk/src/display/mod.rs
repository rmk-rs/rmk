//! Display support.
//!
//! Provides [`DisplayProcessor`] — a processor that subscribes to keyboard
//! state events and renders them on any display implementing [`DisplayDriver`].
//!
//! # Customization
//!
//! The processor is generic over a [`DisplayDriver`] and a [`DisplayRenderer`].
//! The built-in [`LogoRenderer`] displays the RMK logo on startup.  For a
//! full-featured keyboard status display, use [`OledRenderer`] instead.  To draw your own content implement [`DisplayRenderer<C>`]
//! for your color type and pass it via [`DisplayProcessor::with_renderer`].
//!
//! # Feature flags
//!
//! - `display` — base traits and processor (requires `embedded-graphics`)
//! - `ssd1306` — SSD1306 OLED driver support (implies `display`)
//!
//! # Example — SSD1306 with default renderer
//!
//! ```rust,ignore
//! use ssd1306::{I2CDisplayInterface, Ssd1306Async, prelude::*};
//! use rmk::display::DisplayProcessor;
//!
//! let interface = I2CDisplayInterface::new(i2c);
//! let display = Ssd1306Async::new(interface, DisplaySize128x32, DisplayRotation::Rotate0)
//!     .into_buffered_graphics_mode();
//!
//! let mut oled = DisplayProcessor::new(display);
//! run_all!(matrix, oled);
//! ```
//!
//! # Example — custom renderer
//!
//! ```rust,ignore
//! use rmk::display::{DisplayRenderer, DisplayProcessor, RenderContext};
//! use embedded_graphics::{prelude::*, pixelcolor::BinaryColor, text::Text,
//!     mono_font::{ascii::FONT_6X10, MonoTextStyle}};
//!
//! struct BigLayer;
//!
//! impl DisplayRenderer<BinaryColor> for BigLayer {
//!     async fn render<D: DrawTarget<Color = BinaryColor>>(
//!         &mut self, ctx: &RenderContext, display: &mut D,
//!     ) {
//!         let style = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);
//!         let mut buf: heapless::String<8> = heapless::String::new();
//!         core::fmt::write(&mut buf, format_args!("L{}", ctx.layer)).ok();
//!         Text::new(&buf, Point::new(0, 12), style).draw(display).ok();
//!     }
//! }
//!
//! let mut oled = DisplayProcessor::with_renderer(display, BigLayer);
//! run_all!(matrix, oled);
//! ```

pub mod drivers;
mod renderers;

#[cfg(feature = "oled_async")]
pub use display_interface_i2c;
use embassy_futures::select::{Either, Either3, select, select3};
use embassy_time::{Duration, Instant, Ticker, Timer};
use embedded_graphics::prelude::*;
#[cfg(feature = "lcd_async")]
pub use lcd_async;
#[cfg(feature = "oled_async")]
pub use oled_async;
pub use renderers::{LogoRenderer, OledRenderer};
use rmk_macro::processor;
#[cfg(feature = "_ble")]
use rmk_types::connection::ConnectionStatus;
use rmk_types::modifier::ModifierCombination;
#[cfg(feature = "ssd1306")]
pub use ssd1306;

use crate::core_traits::{Processor, Runnable};
#[cfg(feature = "_ble")]
use crate::event::ConnectionStatusChangeEvent;
#[cfg(feature = "split")]
use crate::event::PeripheralBatteryEvent;
use crate::event::{
    ActiveLayerEvent, BatteryStatusEvent, KeyboardEvent, KeyboardEventSource, LedIndicatorEvent, ModifierEvent,
    SleepStateEvent, WpmEvent,
};
#[cfg(feature = "split")]
use crate::event::{CentralConnectedEvent, PeripheralConnectedEvent};
#[cfg(feature = "dongle")]
use crate::event::{DongleState, DongleStateEvent};

/// Snapshot of keyboard state passed to renderers on every redraw.
///
/// Third-party renderers that access these fields must enable the
/// corresponding features in their `Cargo.toml` dependency on `rmk`,
/// and guard access with matching `#[cfg]` attributes.
pub struct RenderContext {
    /// Current active layer index.
    pub layer: u8,
    /// Current words-per-minute estimate.
    pub wpm: u16,
    /// Whether Caps Lock is active.
    pub caps_lock: bool,
    /// Whether Num Lock is active.
    pub num_lock: bool,
    /// Current battery status.
    pub battery: BatteryStatusEvent,
    /// Whether the keyboard is sleeping.
    pub sleeping: bool,
    /// Current connection status: USB, every BLE profile, and the selected profile.
    #[cfg(feature = "_ble")]
    pub connection: ConnectionStatus,
    /// Whether the central is connected (only meaningful on peripherals).
    #[cfg(feature = "split")]
    pub central_connected: bool,
    /// Per-peripheral connection state, indexed by peripheral id.
    #[cfg(feature = "split")]
    pub peripherals_connected: [bool; crate::NUM_SPLIT_PERIPHERALS],
    /// Per-peripheral battery status, indexed by peripheral id.
    #[cfg(feature = "split")]
    pub peripheral_batteries: [BatteryStatusEvent; crate::NUM_SPLIT_PERIPHERALS],
    /// The dongle's link to its keyboard (only meaningful on a dongle).
    #[cfg(feature = "dongle")]
    pub dongle_state: DongleState,
    /// Currently active modifier keys (Shift, Ctrl, Alt, GUI).
    pub modifiers: ModifierCombination,
    /// Whether a key is currently held down.
    pub key_pressed: bool,
    /// Latched true when a key press event arrives, cleared after each render.
    ///
    /// Use this instead of `key_pressed` for detecting new presses in renderers —
    /// it persists even if the key was released before the next render ran.
    pub key_press_latch: bool,
}

impl Default for RenderContext {
    fn default() -> Self {
        Self {
            layer: 0,
            wpm: 0,
            caps_lock: false,
            num_lock: false,
            battery: BatteryStatusEvent(rmk_types::battery::BatteryStatus::Unavailable),
            sleeping: false,
            #[cfg(feature = "_ble")]
            connection: ConnectionStatus::new(),
            #[cfg(feature = "split")]
            central_connected: false,
            #[cfg(feature = "split")]
            peripherals_connected: [false; crate::NUM_SPLIT_PERIPHERALS],
            #[cfg(feature = "split")]
            peripheral_batteries: [BatteryStatusEvent(rmk_types::battery::BatteryStatus::Unavailable);
                crate::NUM_SPLIT_PERIPHERALS],
            #[cfg(feature = "dongle")]
            dongle_state: DongleState::default(),
            modifiers: ModifierCombination::new(),
            key_pressed: false,
            key_press_latch: false,
        }
    }
}

/// Controls whether RMK renders the sleeping context before asking the driver
/// to enter its sleep state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisplaySleepBehavior {
    /// Render and flush once, then call [`DisplayDriver::set_sleeping`].
    ///
    /// This supports displays that need a final sleep frame, including
    /// persistent e-paper and memory displays. It also preserves the existing
    /// behavior of RMK's built-in renderers, which clear while sleeping.
    #[default]
    RenderThenSleep,
    /// Skip rendering and call [`DisplayDriver::set_sleeping`] immediately.
    ///
    /// This supports drivers that retain the current frame or turn the display
    /// off without first transferring another framebuffer.
    SleepImmediately,
}

/// Async display driver trait.
///
/// Extends [`DrawTarget`] with the async I/O operations (`init` and `flush`)
/// that are driver-specific and not covered by `embedded-graphics`.
///
/// RMK provides built-in implementations behind feature flags (e.g. `ssd1306`).
pub trait DisplayDriver: DrawTarget {
    /// Initialize the display hardware.
    fn init(&mut self) -> impl core::future::Future<Output = ()>;
    /// Flush the framebuffer to the display.
    fn flush(&mut self) -> impl core::future::Future<Output = ()>;
    /// Choose how the processor enters the sleeping state.
    fn sleep_behavior(&self) -> DisplaySleepBehavior {
        DisplaySleepBehavior::RenderThenSleep
    }
    /// Apply or leave the driver's sleeping state.
    ///
    /// On sleep, this is called after the optional final render selected by
    /// [`sleep_behavior`](Self::sleep_behavior). On wake, it is called before
    /// the next render. The default is a no-op.
    fn set_sleeping(&mut self, _sleeping: bool) -> impl core::future::Future<Output = ()> {
        core::future::ready(())
    }
}

/// Trait for custom display renderers.
///
/// Generic over the pixel color type `C`, so it works with both monochrome
/// OLEDs (`BinaryColor`) and color LCDs (`Rgb565`, etc.).
///
/// # Example
///
/// ```rust,ignore
/// use rmk::display::{DisplayRenderer, RenderContext};
/// use embedded_graphics::{
///     prelude::*, pixelcolor::BinaryColor, text::Text,
///     mono_font::{ascii::FONT_6X10, MonoTextStyle},
/// };
///
/// struct MyRenderer;
///
/// impl DisplayRenderer<BinaryColor> for MyRenderer {
///     async fn render<D: DrawTarget<Color = BinaryColor>>(
///         &mut self,
///         ctx: &RenderContext,
///         display: &mut D,
///     ) {
///         let style = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);
///         let mut buf: heapless::String<16> = heapless::String::new();
///         core::fmt::write(&mut buf, format_args!("L{} W{}", ctx.layer, ctx.wpm)).ok();
///         Text::new(&buf, Point::new(0, 12), style).draw(display).ok();
///     }
/// }
/// ```
pub trait DisplayRenderer<C: PixelColor> {
    /// Draw the current keyboard state on the display.
    ///
    /// The renderer is responsible for clearing the display if needed.
    /// After this method returns, the caller flushes the display buffer.
    async fn render<D: DrawTarget<Color = C>>(&mut self, ctx: &RenderContext, display: &mut D);
}

/// Processor that renders keyboard state on a display.
///
/// Subscribes to [`ActiveLayerEvent`], [`WpmEvent`], [`LedIndicatorEvent`],
/// and [`BatteryStatusEvent`], redrawing the screen whenever any of these change.
///
/// The rendering is delegated to a [`DisplayRenderer`].  Use [`new`](Self::new)
/// for the built-in [`LogoRenderer`], or [`with_renderer`](Self::with_renderer)
/// for a custom one.
///
/// # Generics
///
/// - `D` — display driver, must implement [`DisplayDriver`].
/// - `R` — the renderer, defaults to [`LogoRenderer`].
#[processor(subscribe = [KeyboardEvent, ActiveLayerEvent, WpmEvent, LedIndicatorEvent, ModifierEvent, BatteryStatusEvent, SleepStateEvent])]
#[cfg_attr(feature = "_ble", processor(subscribe = [ConnectionStatusChangeEvent]))]
#[cfg_attr(feature = "split", processor(subscribe = [PeripheralConnectedEvent, CentralConnectedEvent]))]
#[cfg_attr(feature = "split", processor(subscribe = [PeripheralBatteryEvent]))]
#[cfg_attr(feature = "dongle", processor(subscribe = [DongleStateEvent]))]
#[::rmk::macros::runnable_generated]
pub struct DisplayProcessor<D, R = LogoRenderer>
where
    D: DisplayDriver,
    R: DisplayRenderer<D::Color>,
{
    display: D,
    renderer: R,
    ctx: RenderContext,
    initialized: bool,
    last_render: Instant,
    pending_render: bool,
    /// Minimum time between renders (rate-limiter for event-driven renders).
    min_render_interval: Duration,
    /// Poll interval for animations. `None` disables polling (event-driven only).
    render_interval: Option<Duration>,
}

impl<D> DisplayProcessor<D, LogoRenderer>
where
    D: DisplayDriver,
    LogoRenderer: DisplayRenderer<D::Color>,
{
    /// Create a new display processor with the built-in [`LogoRenderer`].
    ///
    /// Polling is disabled by default — the display only redraws on events.
    /// Use [`with_render_interval`](Self::with_render_interval) to enable
    /// periodic redraws for animations.
    pub fn new(display: D) -> Self {
        Self::with_renderer(display, LogoRenderer)
    }
}

impl<D, R> DisplayProcessor<D, R>
where
    D: DisplayDriver,
    R: DisplayRenderer<D::Color>,
{
    /// Create a new display processor with a custom [`DisplayRenderer`].
    ///
    /// Polling is disabled by default. Call
    /// [`with_render_interval`](Self::with_render_interval) to enable it.
    pub fn with_renderer(display: D, renderer: R) -> Self {
        Self {
            display,
            renderer,
            ctx: RenderContext::default(),
            initialized: false,
            last_render: Instant::from_ticks(0),
            pending_render: false,
            min_render_interval: Duration::from_millis(33),
            render_interval: None,
        }
    }

    /// Set the poll interval for periodic redraws (animations).
    ///
    /// When set, the display redraws at this interval even without events.
    /// Without this, the display only redraws when keyboard state changes.
    pub fn with_render_interval(mut self, interval: Duration) -> Self {
        self.render_interval = Some(interval);
        self
    }

    /// Set the minimum time between event-driven renders.
    ///
    /// When events arrive faster than this interval, redraws are coalesced
    /// and the latest state is drawn once the interval elapses. Default: 33 ms.
    pub fn with_min_render_interval(mut self, interval: Duration) -> Self {
        self.min_render_interval = interval;
        self
    }

    /// Periodic poll — drives animations even when no events arrive.
    async fn poll(&mut self) {
        self.pending_render = true;
        self.render().await;
    }

    fn next_render_wait(&self) -> Option<Duration> {
        if self.pending_render {
            // A redraw was deferred by the rate limiter, so wait only for the
            // remaining time before flushing the latest state.
            Some(
                self.min_render_interval
                    .checked_sub(self.last_render.elapsed())
                    .unwrap_or(Duration::MIN),
            )
        } else {
            None
        }
    }

    /// Redraw the display if enough time has passed since the last render.
    async fn render(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_render) < self.min_render_interval {
            // Keep the newest state dirty so the run loop can flush it later.
            self.pending_render = true;
            return;
        }

        self.render_now().await;
    }

    /// Redraw immediately, bypassing the event rate limiter.
    async fn render_now(&mut self) {
        if !self.initialized {
            self.display.init().await;
            self.initialized = true;
        }

        self.renderer.render(&self.ctx, &mut self.display).await;
        self.ctx.key_press_latch = false;
        self.display.flush().await;

        self.pending_render = false;
        self.last_render = Instant::now();
    }

    async fn on_active_layer_event(&mut self, event: ActiveLayerEvent) {
        self.ctx.layer = event.0;
        self.render().await;
    }

    async fn on_wpm_event(&mut self, event: WpmEvent) {
        self.ctx.wpm = event.0;
        self.render().await;
    }

    async fn on_led_indicator_event(&mut self, event: LedIndicatorEvent) {
        self.ctx.caps_lock = event.0.caps_lock();
        self.ctx.num_lock = event.0.num_lock();
        self.render().await;
    }

    async fn on_battery_status_event(&mut self, event: BatteryStatusEvent) {
        self.ctx.battery = event;
        self.render().await;
    }

    async fn on_keyboard_event(&mut self, event: KeyboardEvent) {
        if matches!(event.source, KeyboardEventSource::TempLayer(_)) {
            return;
        }
        self.ctx.key_pressed = event.pressed;
        if event.pressed {
            self.ctx.key_press_latch = true;
        }
        self.render().await;
    }

    async fn on_modifier_event(&mut self, event: ModifierEvent) {
        self.ctx.modifiers = event.modifier;
        self.render().await;
    }

    async fn on_sleep_state_event(&mut self, event: SleepStateEvent) {
        self.ctx.sleeping = event.0;
        if event.0 {
            match self.display.sleep_behavior() {
                DisplaySleepBehavior::RenderThenSleep => self.render_now().await,
                DisplaySleepBehavior::SleepImmediately => {
                    self.pending_render = false;
                    self.ctx.key_press_latch = false;
                }
            }
            self.display.set_sleeping(true).await;
        } else {
            self.display.set_sleeping(false).await;
            self.render().await;
        }
    }

    #[cfg(feature = "_ble")]
    async fn on_connection_status_change_event(&mut self, event: ConnectionStatusChangeEvent) {
        self.ctx.connection = event.0;
        self.render().await;
    }

    #[cfg(feature = "split")]
    async fn on_peripheral_connected_event(&mut self, event: PeripheralConnectedEvent) {
        if let Some(slot) = self.ctx.peripherals_connected.get_mut(event.id) {
            *slot = event.connected;
        }
        self.render().await;
    }

    #[cfg(feature = "split")]
    async fn on_central_connected_event(&mut self, event: CentralConnectedEvent) {
        self.ctx.central_connected = event.connected;
        self.render().await;
    }

    #[cfg(feature = "split")]
    async fn on_peripheral_battery_event(&mut self, event: PeripheralBatteryEvent) {
        if let Some(slot) = self.ctx.peripheral_batteries.get_mut(event.id) {
            *slot = event.state;
        }
        self.render().await;
    }

    #[cfg(feature = "dongle")]
    async fn on_dongle_state_event(&mut self, event: DongleStateEvent) {
        self.ctx.dongle_state = event.0;
        self.render().await;
    }
}

impl<D, R> Runnable for DisplayProcessor<D, R>
where
    D: DisplayDriver,
    R: DisplayRenderer<D::Color>,
{
    async fn run(&mut self) -> ! {
        use crate::event::{EventSubscriber, StateEvent};
        let mut sub = <Self as Processor>::subscriber();

        // Prime from current state after subscribing, so the first render
        // reflects state that was set before the processor started.
        self.ctx.layer = ActiveLayerEvent::current().0;
        self.ctx.wpm = WpmEvent::current().0;
        let led = LedIndicatorEvent::current().0;
        self.ctx.caps_lock = led.caps_lock();
        self.ctx.num_lock = led.num_lock();
        self.ctx.battery = BatteryStatusEvent::current();
        self.ctx.sleeping = SleepStateEvent::current().0;
        #[cfg(feature = "_ble")]
        {
            self.ctx.connection = crate::state::current_connection_status();
        }
        #[cfg(feature = "split")]
        {
            self.ctx.central_connected = CentralConnectedEvent::current().connected;
        }
        #[cfg(feature = "dongle")]
        {
            self.ctx.dongle_state = DongleStateEvent::current().0;
        }

        self.pending_render = true;
        self.render().await;
        let mut ticker = self.render_interval.map(Ticker::every);

        loop {
            if !self.ctx.sleeping {
                match (ticker.as_mut(), self.next_render_wait()) {
                    // Polling enabled and a redraw is pending: wait for whichever
                    // happens first — the next animation tick, the deferred redraw,
                    // or a new event.
                    (Some(ticker), Some(wait)) => {
                        match select3(ticker.next(), Timer::after(wait), sub.next_event()).await {
                            Either3::First(_) => self.poll().await,
                            Either3::Second(_) => self.render().await,
                            Either3::Third(event) => self.process(event).await,
                        }
                    }
                    // Polling enabled and nothing pending: only animation ticks or
                    // new events can wake the loop.
                    (Some(ticker), None) => match select(ticker.next(), sub.next_event()).await {
                        Either::First(_) => self.poll().await,
                        Either::Second(event) => self.process(event).await,
                    },
                    // Event-driven mode with a deferred redraw: wait until the
                    // rate-limit window closes, unless a new event arrives first.
                    (None, Some(wait)) => match select(Timer::after(wait), sub.next_event()).await {
                        Either::First(_) => self.render().await,
                        Either::Second(event) => self.process(event).await,
                    },
                    // Event-driven mode with nothing pending: just block on events.
                    (None, None) => {
                        let event = sub.next_event().await;
                        self.process(event).await;
                    }
                }
            } else {
                // While sleeping, ignore timers and wait only for state changes.
                let was_sleeping = self.ctx.sleeping;
                let event = sub.next_event().await;
                self.process(event).await;

                if was_sleeping
                    && !self.ctx.sleeping
                    && let Some(ticker) = ticker.as_mut()
                {
                    // Restart the animation cadence after waking up.
                    ticker.reset();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use core::convert::Infallible;

    use embedded_graphics::pixelcolor::BinaryColor;
    use embedded_graphics::prelude::{DrawTarget, OriginDimensions, Pixel, Size};

    use super::*;
    use crate::test_support::test_block_on;

    #[derive(Default)]
    struct TestDisplay {
        init_count: u8,
        flush_count: u8,
        sleep_behavior: DisplaySleepBehavior,
        sleeping: bool,
        transition_flush_count: u8,
    }

    impl OriginDimensions for TestDisplay {
        fn size(&self) -> Size {
            Size::new(128, 32)
        }
    }

    impl DrawTarget for TestDisplay {
        type Color = BinaryColor;
        type Error = Infallible;

        fn draw_iter<I>(&mut self, _pixels: I) -> Result<(), Self::Error>
        where
            I: IntoIterator<Item = Pixel<Self::Color>>,
        {
            Ok(())
        }
    }

    impl DisplayDriver for TestDisplay {
        async fn init(&mut self) {
            self.init_count += 1;
        }

        async fn flush(&mut self) {
            self.flush_count += 1;
        }

        fn sleep_behavior(&self) -> DisplaySleepBehavior {
            self.sleep_behavior
        }

        fn set_sleeping(&mut self, sleeping: bool) -> impl core::future::Future<Output = ()> {
            self.sleeping = sleeping;
            self.transition_flush_count = self.flush_count;
            core::future::ready(())
        }
    }

    #[derive(Default)]
    struct TestRenderer {
        render_count: u8,
        last_wpm: u16,
    }

    impl DisplayRenderer<BinaryColor> for TestRenderer {
        fn render<D: DrawTarget<Color = BinaryColor>>(&mut self, ctx: &RenderContext, _display: &mut D) {
            self.render_count += 1;
            self.last_wpm = ctx.wpm;
        }
    }

    fn processor() -> DisplayProcessor<TestDisplay, TestRenderer> {
        DisplayProcessor::with_renderer(TestDisplay::default(), TestRenderer::default())
    }

    #[test]
    fn wpm_event_requests_a_render() {
        test_block_on(async {
            let mut processor = processor().with_min_render_interval(Duration::MIN);

            processor.on_wpm_update_event(WpmUpdateEvent::new(73)).await;

            assert_eq!(processor.ctx.wpm, 73);
            assert_eq!(processor.renderer.render_count, 1);
            assert_eq!(processor.renderer.last_wpm, 73);
            assert_eq!(processor.display.flush_count, 1);
        });
    }

    #[test]
    fn default_sleep_behavior_flushes_before_the_driver_transition() {
        test_block_on(async {
            let mut processor = processor();
            processor.last_render = Instant::now();

            processor.on_sleep_state_event(SleepStateEvent::new(true)).await;

            assert!(processor.display.sleeping);
            assert_eq!(processor.renderer.render_count, 1);
            assert_eq!(processor.display.flush_count, 1);
            assert_eq!(processor.display.transition_flush_count, 1);
        });
    }

    #[test]
    fn immediate_sleep_behavior_skips_the_final_render() {
        test_block_on(async {
            let mut processor = processor();
            processor.display.sleep_behavior = DisplaySleepBehavior::SleepImmediately;
            processor.last_render = Instant::now();

            processor.on_sleep_state_event(SleepStateEvent::new(true)).await;

            assert!(processor.display.sleeping);
            assert_eq!(processor.renderer.render_count, 0);
            assert_eq!(processor.display.init_count, 0);
            assert_eq!(processor.display.flush_count, 0);
            assert_eq!(processor.display.transition_flush_count, 0);
        });
    }

    #[test]
    fn waking_the_driver_precedes_the_next_render() {
        test_block_on(async {
            let mut processor = processor().with_min_render_interval(Duration::MIN);
            processor.display.sleeping = true;
            processor.ctx.sleeping = true;

            processor.on_sleep_state_event(SleepStateEvent::new(false)).await;

            assert!(!processor.display.sleeping);
            assert_eq!(processor.display.transition_flush_count, 0);
            assert_eq!(processor.renderer.render_count, 1);
            assert_eq!(processor.display.flush_count, 1);
        });
    }
}
