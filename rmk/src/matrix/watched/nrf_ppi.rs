//! nRF52840 [`WatchedMatrixDriver`] for col2row matrices: while a single key is held, PPI samples it and the CPU
//! sleeps. Two or more keys are polled.
//!
//! Each cycle of `matrix_scan_interval_us` ends with a pulse on the watched key's output pin. The key's input edge
//! ends the pulse and clears RTC2, so RTC2 counts the time since the key was last present, and its compares wake
//! the CPU on the first absence and on a confirmed release.

use core::future::{pending, poll_fn};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;

use embassy_futures::select::{select_array, select3};
use embassy_nrf::gpio::{Input, InterruptHandler as GpioInterruptHandler, Level, Output, OutputDrive, Pin, Pull};
use embassy_nrf::gpiote::{self, GpiotePin};
use embassy_nrf::interrupt::Priority;
use embassy_nrf::interrupt::typelevel::{self, Binding, Handler, Interrupt as _};
use embassy_nrf::mode::Async;
use embassy_nrf::pac::common::{RW, Reg, W};
use embassy_nrf::pac::gpiote::vals::{Mode as GpioteMode, Outinit, Polarity};
use embassy_nrf::ppi::{ConfigurableChannel, Event, Ppi, Task};
use embassy_nrf::rtc::{self, CompareChannel, Rtc};
use embassy_nrf::{Peri, pac, peripherals};
use embassy_sync::waitqueue::AtomicWaker;
use embassy_time::{Duration, Instant, Timer};
use futures::future::Either;

use super::{DEBOUNCE_MS, KeyStates, WatchedKey, WatchedMatrixDriver, WatcherFull};
use crate::{DEBOUNCE_THRESHOLD, MATRIX_SCAN_INTERVAL_US};

pub struct PpiMatrixDriver<const ROW: usize, const COL: usize> {
    rows: [PpiInputPin; ROW],
    cols: [PpiOutputPin; COL],
    clock: Clock,
    /// Drives the watched key's output pin.
    pulse: GpioteChannel,
    /// Senses the watched key's input pin.
    sense: GpioteChannel,
    links: Links,
}

impl<const ROW: usize, const COL: usize> PpiMatrixDriver<ROW, COL> {
    pub fn new<I: Binding<typelevel::RTC2, PpiInterruptHandler>>(
        rows: [PpiInputPin; ROW],
        cols: [PpiOutputPin; COL],
        rtc: Peri<'static, peripherals::RTC2>,
        ppi_channels: (
            Peri<'static, impl ConfigurableChannel>,
            Peri<'static, impl ConfigurableChannel>,
        ),
        gpiote_channels: (Peri<'static, impl gpiote::Channel>, Peri<'static, impl gpiote::Channel>),
        _irq: I,
    ) -> Self {
        const {
            core::assert!(
                Clock::INTERVAL_TICKS >= Clock::MIN_CYCLE_TICKS,
                "the PPI matrix needs a matrix_scan_interval_us of at least 123 (4 RTC ticks)"
            );
            core::assert!(
                Clock::PULSE_START + Clock::DEBOUNCE_TICKS < 1 << 24,
                "the PPI matrix's cycle and debounce must fit RTC2's 24-bit compares"
            );
            // With no debounce, the confirmed-absence compare would fire on every pulse.
            core::assert!(
                DEBOUNCE_THRESHOLD >= 1,
                "the PPI matrix needs a debounce time of at least 1 ms"
            );
        }
        let pulse = GpioteChannel(gpiote_channels.0.number());
        let sense = GpioteChannel(gpiote_channels.1.number());
        let clock = Clock::new(rtc);
        // Safety: this driver owns RTC2 and both GPIOTE channels for `'static`, and each register is an event or task
        // endpoint of those peripherals.
        let links = unsafe {
            Links {
                start: Ppi::new_one_to_one(
                    ppi_channels.0,
                    event(pac::RTC2.events_compare(0)),
                    task(pulse.task_set()),
                ),
                edge: Ppi::new_one_to_two(
                    ppi_channels.1,
                    event(sense.event_in()),
                    task(pulse.task_clr()),
                    task(pac::RTC2.tasks_clear()),
                ),
            }
        };
        // MPSL owns priorities 0 and 1.
        typelevel::RTC2::set_priority(Priority::P3);
        Self {
            rows,
            cols,
            clock,
            pulse,
            sense,
            links,
        }
    }

    /// Wait until an input pin other than `watched` goes HIGH. The watched input pin pulses every cycle.
    async fn wait_for_unwatched_high(rows: &mut [PpiInputPin; ROW], watched: Option<u8>) {
        let mut row = 0;
        select_array(rows.each_mut().map(|row_pin| {
            let is_watched = watched == Some(row);
            row += 1;
            if is_watched {
                Either::Left(pending())
            } else {
                Either::Right(row_pin.pin.wait_for_high())
            }
        }))
        .await;
    }
}

impl<const ROW: usize, const COL: usize> WatchedMatrixDriver<ROW, COL> for PpiMatrixDriver<ROW, COL> {
    fn scan(&mut self) -> [[bool; ROW]; COL] {
        // A watch leaves the output pins of unwatched keys HIGH.
        for col_pin in &mut self.cols {
            col_pin.set_low();
        }
        let mut active = [[false; ROW]; COL];
        for (col_pin, active) in self.cols.iter_mut().zip(&mut active) {
            // Let the input pins discharge from the previous output pin.
            cortex_m::asm::delay(64);
            col_pin.set_high();
            for (row_pin, active) in self.rows.iter().zip(active) {
                *active = row_pin.is_high();
            }
            col_pin.set_low();
        }
        active
    }

    async fn watch(&mut self, keys: &mut KeyStates<ROW, COL>) -> Result<(), WatcherFull> {
        let watched = {
            let mut needing_watch = keys.needing_watch();
            let first = needing_watch.next();
            if needing_watch.next().is_some() {
                return Err(WatcherFull);
            }
            first
        };
        // A press on an unwatched output pin, which stays HIGH, raises its input pin.
        for (col, col_pin) in self.cols.iter_mut().enumerate() {
            if watched.is_none_or(|(pos, _)| pos.col as usize != col) {
                col_pin.set_high();
            }
        }
        let Some((pos, key)) = watched else {
            Self::wait_for_unwatched_high(&mut self.rows, None).await;
            return Ok(());
        };

        // The guards drop in reverse order: the links, RTC2, then the GPIOTE channels, which give the pins back to
        // GPIO.
        let (slept_at, woke_at, count, seen) = {
            let stopped = self.clock.stopped();
            let _pulse = self.pulse.drive(&self.cols[pos.col as usize]);
            let sense = self.sense.sense(&self.rows[pos.row as usize]);
            let running = stopped.start(key);
            let links = self.links.enable();
            let slept_at = Instant::now();

            let woke = poll_fn(|cx| {
                WAKER.register(cx.waker());
                if WOKE.load(Ordering::Relaxed) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            // The hardware can't time a steady press, so wake when the press debounce ends.
            let press_debounce_end = match key {
                WatchedKey::Pressing(left) => Either::Left(Timer::at(slept_at + Duration::from_millis(left.into()))),
                WatchedKey::Held | WatchedKey::Releasing(_) => Either::Right(pending()),
            };
            select3(
                woke,
                Self::wait_for_unwatched_high(&mut self.rows, Some(pos.row)),
                press_debounce_end,
            )
            .await;
            let woke_at = Instant::now();
            // Stop the loop first, so no edge clears the count and a doubled COMPARE event can't start a pulse.
            drop(links);
            (slept_at, woke_at, running.count(), sense.triggered())
        };

        // The watched output pin is LOW again and the others HIGH, so an input pin that reads HIGH is held by an
        // unwatched key, which hides the watched key's edges. Let it discharge first, as in `scan`.
        cortex_m::asm::delay(64);
        let masked = self.rows[pos.row as usize].is_high();
        let absent_ticks = Clock::absent_before(key, seen) + count.saturating_sub(Clock::PULSE_START);
        // Only the sleep counts, not the setup before it, so a press debounce never ends early.
        let slept = (woke_at - slept_at).as_millis().min(DEBOUNCE_MS.into()) as u8;
        let time_left = match key {
            // A masked key may be present, so it keeps its reported state, and the next scan decides.
            WatchedKey::Held | WatchedKey::Releasing(_) if masked => None,
            // Whole milliseconds, rounded down, so a release debounce never ends early.
            WatchedKey::Held | WatchedKey::Releasing(_) => (absent_ticks > 0).then(|| {
                let absent_ms = (absent_ticks as u64 * 1000 / 32_768) as u32;
                (DEBOUNCE_MS as u32).saturating_sub(absent_ms) as u8
            }),
            // A missed pulse is a bounce, which restarts the press debounce, unless the input pin is masked.
            WatchedKey::Pressing(_) if self.clock.hit_first_absence() && !masked => Some(DEBOUNCE_MS),
            WatchedKey::Pressing(left) => Some(left.saturating_sub(slept)),
        };
        keys.set_time_left(pos, time_left);
        Ok(())
    }
}

/// RTC2, the watched key's counter: CC0 starts the pulse, CC1 wakes the CPU on the first absence and CC2 on a
/// confirmed release. A CPU access to a running RTC can fire a COMPARE event twice (nRF52840 anomaly 179), so only
/// a [`Stopped`] clock is written, and the interrupt only masks itself in the NVIC.
struct Clock(Rtc<'static>);

impl Clock {
    /// The scan interval in ticks of 30.5 µs, rounded down.
    const INTERVAL_TICKS: u32 = (MATRIX_SCAN_INTERVAL_US as u64 * 32_768 / 1_000_000) as u32;
    /// The CPU writes the compares at a count of 0, and a compare written as the count or the count + 1 may not
    /// fire.
    const MIN_CYCLE_TICKS: u32 = 4;
    /// The interval, raised to the minimum: every nRF52840 `async_matrix` build compiles the driver, so a shorter
    /// interval is only rejected in [`PpiMatrixDriver::new`].
    const CYCLE_TICKS: u32 = if Self::INTERVAL_TICKS < Self::MIN_CYCLE_TICKS {
        Self::MIN_CYCLE_TICKS
    } else {
        Self::INTERVAL_TICKS
    };
    /// A CLEAR from PPI lands one tick late, so the cycle of a present key lasts `CYCLE_TICKS`.
    const PULSE_START: u32 = Self::CYCLE_TICKS - 1;
    /// A present key's CLEAR always lands before it.
    const FIRST_ABSENCE: u32 = Self::PULSE_START + 2;
    /// The release debounce, rounded up.
    const DEBOUNCE_TICKS: u32 = (DEBOUNCE_MS as u32 * 32_768).div_ceil(1000);
    /// STOP, CLEAR and START take effect up to ~46 µs late: 62 µs at 64 MHz.
    const TASK_DELAY_CYCLES: u32 = 62 * 64;

    fn new(rtc: Peri<'static, peripherals::RTC2>) -> Self {
        // Prescaler 0 always fits; `let else` avoids pulling in `core::fmt`.
        let Ok(mut rtc) = Rtc::new(rtc, 0) else { unreachable!() };
        for compare in [
            rtc::Interrupt::Compare0,
            rtc::Interrupt::Compare1,
            rtc::Interrupt::Compare2,
        ] {
            rtc.enable_event(compare);
        }
        Self(rtc)
    }

    /// Wait until the STOP of the last watch has taken effect.
    fn stopped(&mut self) -> Stopped<'_> {
        cortex_m::asm::delay(Self::TASK_DELAY_CYCLES);
        Stopped(&mut self.0)
    }

    fn hit_first_absence(&self) -> bool {
        self.0.is_event_triggered(rtc::Interrupt::Compare1)
    }

    /// The ticks `key` was absent before the watch, rounded down, unless it was `seen` during it.
    fn absent_before(key: WatchedKey, seen: bool) -> u32 {
        match key {
            WatchedKey::Releasing(left) if !seen => (DEBOUNCE_MS - left) as u32 * 32_768 / 1000,
            WatchedKey::Releasing(_) | WatchedKey::Held | WatchedKey::Pressing(_) => 0,
        }
    }
}

/// RTC2 stopped at a count of 0.
#[must_use]
struct Stopped<'a>(&'a mut Rtc<'static>);

impl<'a> Stopped<'a> {
    /// Count for `key`, waking on the compares that matter for it. The first pulse comes at the end of the cycle,
    /// about a cycle after the CPU's scan.
    fn start(self, key: WatchedKey) -> Running<'a> {
        let rtc = self.0;
        // Less what was absent before the watch, so the count reads a whole debounce at the wake.
        let confirmed = Clock::PULSE_START + Clock::DEBOUNCE_TICKS - Clock::absent_before(key, false);
        for (compare, ticks) in [
            (CompareChannel::_0, Clock::PULSE_START),
            (CompareChannel::_1, Clock::FIRST_ABSENCE),
            (CompareChannel::_2, confirmed),
        ] {
            // `PpiMatrixDriver::new` checks that they fit.
            let _ = rtc.set_compare(compare, ticks);
        }
        for (wake, on) in [
            (rtc::Interrupt::Compare1, key.active()),
            (rtc::Interrupt::Compare2, key.pressed()),
        ] {
            rtc.reset_event(wake);
            if on {
                rtc.enable_interrupt(wake, false);
            }
        }
        WOKE.store(false, Ordering::Relaxed);
        typelevel::RTC2::unpend();
        unsafe { typelevel::RTC2::enable() };
        rtc.enable();
        Running(rtc)
    }
}

/// RTC2 counting. Dropping it stops and clears RTC2, so the next watch writes it at a count of 0.
#[must_use]
struct Running<'a>(&'a mut Rtc<'static>);

impl Running<'_> {
    fn count(&self) -> u32 {
        self.0.read()
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        typelevel::RTC2::disable();
        self.0.disable();
        self.0.clear();
        self.0.disable_interrupt(rtc::Interrupt::Compare1, false);
        self.0.disable_interrupt(rtc::Interrupt::Compare2, false);
    }
}

/// The two PPI links, made once: CC0 starts the pulse, and the input edge ends it and clears RTC2.
struct Links {
    start: Ppi<'static, 1, 1>,
    edge: Ppi<'static, 1, 2>,
}

impl Links {
    fn enable(&mut self) -> Enabled<'_> {
        self.edge.enable();
        self.start.enable();
        Enabled(self)
    }
}

/// The links while enabled. Dropping it stops the loop at once.
#[must_use]
struct Enabled<'a>(&'a mut Links);

impl Drop for Enabled<'_> {
    fn drop(&mut self) {
        self.0.start.disable();
        self.0.edge.disable();
    }
}

// PPI endpoints for RTC2 and for GPIOTE channels whose pins remain GPIO. Embassy offers none for either.
// Safety: the caller must own the peripheral for `'static`, and `reg` must be one of its event or task registers.
unsafe fn event(reg: Reg<u32, RW>) -> Event<'static> {
    unsafe { Event::new_unchecked(NonNull::new_unchecked(reg.as_ptr())) }
}

unsafe fn task(reg: Reg<u32, W>) -> Task<'static> {
    unsafe { Task::new_unchecked(NonNull::new_unchecked(reg.as_ptr())) }
}

/// A GPIOTE channel. The matrix pins stay GPIO pins: a channel takes over a pin only while it is [`Assigned`].
struct GpioteChannel(usize);

impl GpioteChannel {
    /// Drive `pin` from this channel's tasks, starting LOW.
    fn drive(&mut self, pin: &PpiOutputPin) -> Assigned<'_> {
        pac::GPIOTE.config(self.0).write(|w| {
            w.set_mode(GpioteMode::Task);
            w.set_psel(pin.id % 32);
            w.set_port(pin.id >= 32);
            w.set_polarity(Polarity::None);
            w.set_outinit(Outinit::Low);
        });
        Assigned(self)
    }

    /// Fire this channel's event when `pin` rises.
    fn sense(&mut self, pin: &PpiInputPin) -> Assigned<'_> {
        pac::GPIOTE.config(self.0).write(|w| {
            w.set_mode(GpioteMode::Event);
            w.set_psel(pin.id % 32);
            w.set_port(pin.id >= 32);
            w.set_polarity(Polarity::LoToHi);
        });
        self.event_in().write_value(0);
        Assigned(self)
    }

    fn task_set(&self) -> Reg<u32, W> {
        pac::GPIOTE.tasks_set(self.0)
    }

    fn task_clr(&self) -> Reg<u32, W> {
        pac::GPIOTE.tasks_clr(self.0)
    }

    fn event_in(&self) -> Reg<u32, RW> {
        pac::GPIOTE.events_in(self.0)
    }
}

/// A GPIOTE channel controlling a pin. Dropping it gives the pin back to GPIO.
#[must_use]
struct Assigned<'a>(&'a mut GpioteChannel);

impl Assigned<'_> {
    fn triggered(&self) -> bool {
        self.0.event_in().read() != 0
    }
}

impl Drop for Assigned<'_> {
    fn drop(&mut self) {
        pac::GPIOTE.config(self.0.0).write(|w| w.set_mode(GpioteMode::Disabled));
    }
}

static WAKER: AtomicWaker = AtomicWaker::new();
/// Set by the RTC2 interrupt, so the task never reads the running RTC to find out why it woke.
static WOKE: AtomicBool = AtomicBool::new(false);

/// Wakes the matrix from RTC2. Only the compares the watched key needs are enabled, so any interrupt is a wake.
pub struct PpiInterruptHandler;

impl Handler<typelevel::RTC2> for PpiInterruptHandler {
    unsafe fn on_interrupt() {
        typelevel::RTC2::disable();
        WOKE.store(true, Ordering::Relaxed);
        WAKER.wake();
    }
}

pub struct PpiInputPin {
    pin: Input<'static, Async>,
    id: u8,
}

impl PpiInputPin {
    pub fn new<T: GpiotePin>(
        pin: Peri<'static, T>,
        irq: impl Binding<T::Interrupt, GpioInterruptHandler<T>> + 'static,
    ) -> Self {
        let id = pin.psel_bits().0 as u8;
        Self {
            pin: Input::new_async(pin, irq, Pull::Down),
            id,
        }
    }

    /// Read the pin level (also used by generated bootmagic checks).
    pub fn is_high(&self) -> bool {
        self.pin.is_high()
    }
}

pub struct PpiOutputPin {
    pin: Output<'static>,
    id: u8,
}

impl PpiOutputPin {
    pub fn new(pin: Peri<'static, impl Pin>) -> Self {
        let id = pin.psel_bits().0 as u8;
        Self {
            pin: Output::new(pin, Level::Low, OutputDrive::Standard),
            id,
        }
    }

    /// Drive the pin HIGH (also used by generated bootmagic checks).
    pub fn set_high(&mut self) {
        self.pin.set_high();
    }

    /// Drive the pin LOW (also used by generated bootmagic checks).
    pub fn set_low(&mut self) {
        self.pin.set_low();
    }
}
