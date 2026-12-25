//! nRF52840 [`WatchedMatrixDriver`] for col2row matrices: while a single key reads pressed, PPI samples it and the
//! CPU sleeps. Two or more keys are polled.
//!
//! Each cycle of `matrix_scan_interval_us` ends with a pulse on the pressed key's output pin. The key's input edge
//! ends the pulse and clears RTC2, so RTC2 only reaches its wake compare when a pulse finds the input pin LOW or
//! already HIGH. Every other output pin stays HIGH, so any other key that closes raises its input pin and wakes the
//! CPU through GPIO.

use core::future::{pending, poll_fn};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;

use embassy_futures::select::{select, select_array, select3};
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
use embassy_time::Timer;
use futures::future::Either;

use super::{KeyStates, WatchedKey, WatchedMatrixDriver, WatcherFull};
use crate::{DEBOUNCE_THRESHOLD, MATRIX_SCAN_INTERVAL_US};

pub struct PpiMatrixDriver<const ROW: usize, const COL: usize> {
    rows: [PpiInputPin; ROW],
    cols: [PpiOutputPin; COL],
    clock: Clock,
    /// Drives the pressed key's output pin.
    pulse: GpioteChannel,
    /// Senses the pressed key's input pin.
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
                Clock::MISSED_EDGE < 1 << 24,
                "the PPI matrix's cycle must fit RTC2's 24-bit compares"
            );
            // With no debounce, a debouncing key's watch would end as soon as it armed the hardware.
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

    /// Wait until an input pin other than `pulsed` goes HIGH. The pulsed input pin rises every cycle.
    async fn wait_for_unpulsed_high(rows: &mut [PpiInputPin; ROW], pulsed: Option<u8>) {
        let mut row = 0;
        select_array(rows.each_mut().map(|row_pin| {
            let is_pulsed = pulsed == Some(row);
            row += 1;
            if is_pulsed {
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

    async fn watch(&mut self, keys: &KeyStates<ROW, COL>) -> Result<(), WatcherFull> {
        let watched = {
            let mut needing_watch = keys.needing_watch();
            let first = needing_watch.next();
            if needing_watch.next().is_some() {
                return Err(WatcherFull);
            }
            first
        };
        let debounce_end = match watched {
            Some((_, WatchedKey::Pressing(left) | WatchedKey::Releasing(left))) => {
                Either::Left(Timer::after_millis(left.into()))
            }
            Some((_, WatchedKey::Held)) | None => Either::Right(pending()),
        };
        // A key that reads pressed holds its input pin HIGH under a HIGH output pin, so only it is pulsed. Any other
        // key that closes, including a releasing key that bounces back, raises its input pin.
        let pulsed = watched.and_then(|(pos, key)| key.active().then_some(pos));
        for (col, col_pin) in self.cols.iter_mut().enumerate() {
            if pulsed.is_none_or(|pos| pos.col as usize != col) {
                col_pin.set_high();
            }
        }
        let Some(pos) = pulsed else {
            select(Self::wait_for_unpulsed_high(&mut self.rows, None), debounce_end).await;
            return Ok(());
        };

        // The guards drop in reverse order: the links, RTC2, then the GPIOTE channels, which give the pins back to
        // GPIO. Dropping the links first stops the loop, so a doubled COMPARE event can't start a pulse.
        let stopped = self.clock.stopped();
        let _pulse = self.pulse.drive(&self.cols[pos.col as usize]);
        let _sense = self.sense.sense(&self.rows[pos.row as usize]);
        let _running = stopped.start();
        let _links = self.links.enable();
        let woke = poll_fn(|cx| {
            WAKER.register(cx.waker());
            if WOKE.load(Ordering::Relaxed) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });
        select3(
            woke,
            Self::wait_for_unpulsed_high(&mut self.rows, Some(pos.row)),
            debounce_end,
        )
        .await;
        Ok(())
    }
}

/// RTC2, the pressed key's counter: CC0 starts the pulse, and CC1 wakes the CPU when a pulse gets no edge. A CPU
/// access to a running RTC can fire a COMPARE event twice (nRF52840 anomaly 179), so the compares and the interrupt
/// are set once in [`Clock::new`], a watch only starts a [`Stopped`] clock, and the interrupt only masks itself in
/// the NVIC.
struct Clock(Rtc<'static>);

impl Clock {
    /// The scan interval in ticks of 30.5 µs, rounded down.
    const INTERVAL_TICKS: u32 = (MATRIX_SCAN_INTERVAL_US as u64 * 32_768 / 1_000_000) as u32;
    /// The compares are written at a count of 0, and a compare written as the count or the count + 1 may not fire.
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
    const MISSED_EDGE: u32 = Self::PULSE_START + 2;
    /// STOP, CLEAR and START take effect up to ~46 µs late: 62 µs at 64 MHz.
    const TASK_DELAY_CYCLES: u32 = 62 * 64;

    fn new(rtc: Peri<'static, peripherals::RTC2>) -> Self {
        // Prescaler 0 always fits; `let else` avoids pulling in `core::fmt`.
        let Ok(mut rtc) = Rtc::new(rtc, 0) else { unreachable!() };
        // `PpiMatrixDriver::new` checks that they fit.
        let _ = rtc.set_compare(CompareChannel::_0, Self::PULSE_START);
        let _ = rtc.set_compare(CompareChannel::_1, Self::MISSED_EDGE);
        // PPI takes CC0's event; CC1 only wakes the CPU, which its interrupt enable alone does.
        rtc.enable_event(rtc::Interrupt::Compare0);
        rtc.enable_interrupt(rtc::Interrupt::Compare1, false);
        Self(rtc)
    }

    /// Wait until the STOP of the last watch has taken effect.
    fn stopped(&mut self) -> Stopped<'_> {
        cortex_m::asm::delay(Self::TASK_DELAY_CYCLES);
        Stopped(&mut self.0)
    }
}

/// RTC2 stopped at a count of 0.
#[must_use]
struct Stopped<'a>(&'a mut Rtc<'static>);

impl<'a> Stopped<'a> {
    /// Count and wake when a pulse gets no edge. The first pulse comes at the end of the cycle, about a cycle after
    /// the CPU's scan.
    fn start(self) -> Running<'a> {
        let rtc = self.0;
        rtc.reset_event(rtc::Interrupt::Compare1);
        // Read it back, so the cleared event has reached RTC2 before the NVIC drops the pending interrupt.
        let _ = rtc.is_event_triggered(rtc::Interrupt::Compare1);
        WOKE.store(false, Ordering::Relaxed);
        typelevel::RTC2::unpend();
        unsafe { typelevel::RTC2::enable() };
        rtc.enable();
        Running(rtc)
    }
}

/// RTC2 counting. Dropping it stops and clears RTC2, so the next watch starts it at a count of 0.
#[must_use]
struct Running<'a>(&'a mut Rtc<'static>);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        typelevel::RTC2::disable();
        self.0.disable();
        self.0.clear();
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

impl Drop for Assigned<'_> {
    fn drop(&mut self) {
        pac::GPIOTE.config(self.0.0).write(|w| w.set_mode(GpioteMode::Disabled));
    }
}

static WAKER: AtomicWaker = AtomicWaker::new();
/// Set by the RTC2 interrupt, so the task never reads the running RTC to find out why it woke.
static WOKE: AtomicBool = AtomicBool::new(false);

/// Wakes the matrix from RTC2. Only CC1 is enabled, so any interrupt is a wake.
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
