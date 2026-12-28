//! nRF52840 [`WatchedMatrixDriver`] for col2row matrices: while up to [`MAX_KEYS`] keys read pressed, hardware
//! samples them and the CPU sleeps. More keys are polled.
//!
//! Every cycle of `matrix_scan_interval_us` (at least 122 µs), RTC2 starts a PWM sequence that pulses the pressed
//! keys' output pins one after another, one PWM period of 8 µs each. A PPI group per output pin routes the input
//! edges of its period:
//!
//! - Each pressed key has a counter. The edge of its own pulse clears it and the end of the sequence counts it, so
//!   it only reaches 2 when a pulse finds the key's input pin LOW or already HIGH.
//! - One more counter counts every edge on the pressed keys' input pins. A cycle has one edge per pressed key, so
//!   another edge is another key that closed on those pins.
//!
//! Every other output pin stays HIGH, so a key that closes on any other input pin raises it and wakes the CPU
//! through GPIO.
//!
//! The driver takes RTC2, PWM0, TIMER1 to TIMER4, [`PPI_CHANNELS`] PPI channels, 3 PPI groups and 3 GPIOTE
//! channels.

use core::future::{pending, poll_fn};
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;

use embassy_futures::select::{select, select_array, select3};
use embassy_nrf::gpio::{Input, InterruptHandler as GpioInterruptHandler, Level, Output, OutputDrive, Pin, Pull};
use embassy_nrf::gpiote::{self, GpiotePin};
use embassy_nrf::interrupt::Priority;
use embassy_nrf::interrupt::typelevel::{self, Binding, Handler, Interrupt as _};
use embassy_nrf::mode::Async;
use embassy_nrf::pac::common::{Access, Reg};
use embassy_nrf::pac::gpiote::vals::{Mode as GpioteMode, Polarity};
use embassy_nrf::pac::pwm::vals::{Load, Prescaler};
use embassy_nrf::pac::timer::Timer as TimerRegs;
use embassy_nrf::pac::timer::vals::Mode as TimerMode;
use embassy_nrf::ppi::{ConfigurableChannel, Group};
use embassy_nrf::rtc::{self, CompareChannel, Rtc};
use embassy_nrf::{Peri, pac, peripherals};
use embassy_sync::waitqueue::AtomicWaker;
use embassy_time::Timer;
use futures::future::Either;
use rmk_types::key_position::KeyPos;

use super::{KeyStates, WatchedMatrixDriver, WatcherFull};
use crate::MATRIX_SCAN_INTERVAL_US;

/// The most keys the hardware watches together: one counter each.
pub const MAX_KEYS: usize = 3;
/// PPI channels the driver takes. Three keys on three output and three input pins use them all.
pub const PPI_CHANNELS: usize = 13;

/// The counters of the pressed keys.
const KEY_COUNTERS: [TimerRegs; MAX_KEYS] = [pac::TIMER1, pac::TIMER2, pac::TIMER3];
/// Counts the edges of a cycle on the pressed keys' input pins.
const EDGE_COUNTER: TimerRegs = pac::TIMER4;
/// A key counter is cleared by the key's edge and counted once a cycle.
const MISSED_EDGE: u32 = 2;

/// The PWM counts at 1 MHz.
const PWM_PRESCALER: Prescaler = Prescaler::Div16;
/// A period of 8 µs per output pin.
const PWM_TOP: u16 = 8;
/// The output pin is LOW for the first 6 µs of its period, letting the input pins discharge, and HIGH for the last 2 µs.
const PWM_PULSE: u16 = 6;
/// A compare the counter never reaches: LOW for the whole period.
const PWM_IDLE: u16 = PWM_TOP;
/// A period per pulsed output pin, then one in which every pin idles: a stopped PWM holds the levels of its last
/// period.
const SEQUENCE_LEN: usize = 4 * (MAX_KEYS + 1);
/// A PWM period with a margin for the sequence's start, in iterations of `asm::delay`: these take at least 3 CPU
/// cycles each, so at least 10 µs at 64 MHz.
const PWM_PERIOD_DELAY: u32 = 10 * 64 / 3 + 1;

/// A PPI channel the driver routes by number.
pub struct PpiChannel(u8);

impl PpiChannel {
    pub fn new(channel: Peri<'static, impl ConfigurableChannel>) -> Self {
        Self(channel.number() as u8)
    }
}

/// A PPI channel group the driver uses by number.
pub struct PpiGroup(u8);

impl PpiGroup {
    pub fn new(group: Peri<'static, impl Group>) -> Self {
        Self(group.number() as u8)
    }
}

/// A GPIOTE channel. The matrix pins stay GPIO pins: a channel senses an input pin only during a watch.
pub struct GpioteChannel(u8);

impl GpioteChannel {
    pub fn new(channel: Peri<'static, impl gpiote::Channel>) -> Self {
        Self(channel.number() as u8)
    }
}

pub struct PwmMatrixDriver<const ROW: usize, const COL: usize> {
    rows: [PwmInputPin; ROW],
    cols: [PwmOutputPin; COL],
    clock: Clock,
    ppi: [PpiChannel; PPI_CHANNELS],
    groups: [PpiGroup; MAX_KEYS],
    gpiote: [GpioteChannel; MAX_KEYS],
    /// The PWM sequence: a period per pulsed output pin and an idle one, a compare per PWM channel.
    sequence: [u16; SEQUENCE_LEN],
}

impl<const ROW: usize, const COL: usize> PwmMatrixDriver<ROW, COL> {
    #[allow(clippy::too_many_arguments)]
    pub fn new<I>(
        rows: [PwmInputPin; ROW],
        cols: [PwmOutputPin; COL],
        rtc: Peri<'static, peripherals::RTC2>,
        _pwm: Peri<'static, peripherals::PWM0>,
        _timers: (
            Peri<'static, peripherals::TIMER1>,
            Peri<'static, peripherals::TIMER2>,
            Peri<'static, peripherals::TIMER3>,
            Peri<'static, peripherals::TIMER4>,
        ),
        ppi: [PpiChannel; PPI_CHANNELS],
        groups: [PpiGroup; MAX_KEYS],
        gpiote: [GpioteChannel; MAX_KEYS],
        _irq: I,
    ) -> Self
    where
        I: Binding<typelevel::TIMER1, PwmInterruptHandler>
            + Binding<typelevel::TIMER2, PwmInterruptHandler>
            + Binding<typelevel::TIMER3, PwmInterruptHandler>
            + Binding<typelevel::TIMER4, PwmInterruptHandler>,
    {
        const {
            core::assert!(
                Clock::CYCLE_TICKS < 1 << 24,
                "the PWM matrix's cycle must fit RTC2's 24-bit compares"
            );
        }
        let pwm = pac::PWM0;
        pwm.prescaler().write(|w| w.set_prescaler(PWM_PRESCALER));
        pwm.countertop().write(|w| w.set_countertop(PWM_TOP));
        pwm.decoder().write(|w| w.set_load(Load::Individual));
        // REFRESH resets to 1, which plays every period twice.
        pwm.dma().seq(0).refresh().write_value(pac::pwm::regs::Refresh(0));
        pwm.dma().seq(0).enddelay().write_value(pac::pwm::regs::Enddelay(0));
        pwm.shorts().write(|w| w.set_seqend0_stop(true));
        for timer in KEY_COUNTERS.into_iter().chain([EDGE_COUNTER]) {
            timer.mode().write(|w| w.set_mode(TimerMode::LowPowerCounter));
            timer.cc(0).write_value(MISSED_EDGE);
            timer.intenset().write(|w| w.set_compare(0, true));
        }
        // MPSL owns priorities 0 and 1: these only wake the matrix task.
        typelevel::TIMER1::set_priority(Priority::P3);
        typelevel::TIMER2::set_priority(Priority::P3);
        typelevel::TIMER3::set_priority(Priority::P3);
        typelevel::TIMER4::set_priority(Priority::P3);
        Self {
            rows,
            cols,
            clock: Clock::new(rtc),
            ppi,
            groups,
            gpiote,
            sequence: [PWM_IDLE; SEQUENCE_LEN],
        }
    }

    /// Wait until an input pin that isn't `pulsed` goes HIGH. The pulsed input pins rise every cycle.
    async fn wait_for_unpulsed_high(rows: &mut [PwmInputPin; ROW], pulsed: &[u8]) {
        let mut row = 0;
        select_array(rows.each_mut().map(|row_pin| {
            let is_pulsed = pulsed.contains(&row);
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

impl<const ROW: usize, const COL: usize> WatchedMatrixDriver<ROW, COL> for PwmMatrixDriver<ROW, COL> {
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
            // As long as `Matrix` waits: the input pins rise through the keys' diodes.
            crate::matrix::wait_output_settle();
            for (row_pin, active) in self.rows.iter().zip(active) {
                *active = row_pin.is_high();
            }
            col_pin.set_low();
        }
        active
    }

    async fn watch(&mut self, keys: &KeyStates<ROW, COL>) -> Result<(), WatcherFull> {
        // Only a key that reads pressed is pulsed. Any other key that closes, including a releasing key that bounces
        // back, makes an edge the pulsed keys don't account for, or raises an input pin none of them is on.
        let mut pulsed = Pulsed::new();
        let mut debounce_left: Option<u16> = None;
        for (pos, key) in keys.needing_watch() {
            if key.active() {
                pulsed.add(pos)?;
            }
            if let Some(left) = key.debounce_left() {
                debounce_left = Some(debounce_left.map_or(left, |least| least.min(left)));
            }
        }
        let debounce_end = match debounce_left {
            Some(left) => Either::Left(Timer::after_millis(left.into())),
            None => Either::Right(pending()),
        };
        for (col, col_pin) in self.cols.iter_mut().enumerate() {
            if !pulsed.cols().contains(&(col as u8)) {
                col_pin.set_high();
            }
        }
        if pulsed.keys().is_empty() {
            select(Self::wait_for_unpulsed_high(&mut self.rows, &[]), debounce_end).await;
            return Ok(());
        }

        // The guard stops the hardware in reverse order of its start, and gives the pins back to GPIO.
        let stopped = self.clock.stopped();
        let _watch = Watch::start(
            stopped,
            &pulsed,
            &self.rows,
            &self.cols,
            &self.ppi,
            &self.groups,
            &self.gpiote,
            &mut self.sequence,
        );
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
            Self::wait_for_unpulsed_high(&mut self.rows, pulsed.rows()),
            debounce_end,
        )
        .await;
        Ok(())
    }
}

/// The keys of a watch that read pressed, with the output and input pins they are on.
struct Pulsed {
    keys: [KeyPos; MAX_KEYS],
    cols: [u8; MAX_KEYS],
    rows: [u8; MAX_KEYS],
    key_count: usize,
    col_count: usize,
    row_count: usize,
}

impl Pulsed {
    fn new() -> Self {
        Self {
            keys: [KeyPos { row: 0, col: 0 }; MAX_KEYS],
            cols: [0; MAX_KEYS],
            rows: [0; MAX_KEYS],
            key_count: 0,
            col_count: 0,
            row_count: 0,
        }
    }

    fn add(&mut self, pos: KeyPos) -> Result<(), WatcherFull> {
        if self.key_count == MAX_KEYS {
            return Err(WatcherFull);
        }
        self.keys[self.key_count] = pos;
        self.key_count += 1;
        if !self.cols().contains(&pos.col) {
            self.cols[self.col_count] = pos.col;
            self.col_count += 1;
        }
        if !self.rows().contains(&pos.row) {
            self.rows[self.row_count] = pos.row;
            self.row_count += 1;
        }
        Ok(())
    }

    fn keys(&self) -> &[KeyPos] {
        &self.keys[..self.key_count]
    }

    fn cols(&self) -> &[u8] {
        &self.cols[..self.col_count]
    }

    fn rows(&self) -> &[u8] {
        &self.rows[..self.row_count]
    }
}

/// A running watch. Dropping it stops the hardware and gives the pins back to GPIO.
#[must_use]
struct Watch<'a> {
    rtc: &'a mut Rtc<'static>,
    /// Every PPI channel the watch routed.
    channels: u32,
    /// PWM periods in the sequence.
    periods: u32,
    gpiote: &'a [GpioteChannel],
}

impl<'a> Watch<'a> {
    #[allow(clippy::too_many_arguments)]
    fn start<const ROW: usize, const COL: usize>(
        stopped: Stopped<'a>,
        pulsed: &Pulsed,
        rows: &[PwmInputPin; ROW],
        cols: &[PwmOutputPin; COL],
        ppi: &[PpiChannel; PPI_CHANNELS],
        groups: &[PpiGroup; MAX_KEYS],
        gpiote: &'a [GpioteChannel; MAX_KEYS],
        sequence: &mut [u16; SEQUENCE_LEN],
    ) -> Self {
        let (pwm, ppi_regs, gpiote_regs) = (pac::PWM0, pac::PPI, pac::GPIOTE);
        let (keys, pulsed_cols, pulsed_rows) = (pulsed.keys(), pulsed.cols(), pulsed.rows());
        let gpiote = &gpiote[..pulsed_rows.len()];

        // One PWM period per pulsed output pin, in which only that pin's PWM channel pulses, and an idle period.
        sequence.fill(PWM_IDLE);
        for (step, &col) in pulsed_cols.iter().enumerate() {
            sequence[4 * step + step] = PWM_PULSE;
            pwm.psel().out(step).write(|w| {
                let pin = cols[col as usize].id;
                w.set_pin(pin % 32);
                w.set_port(pin >= 32);
                w.set_connect(pac::shared::vals::Connect::Connected);
            });
        }
        pwm.dma().seq(0).ptr().write_value(sequence.as_ptr() as u32);
        pwm.dma()
            .seq(0)
            .maxcnt()
            .write(|w| w.set_maxcnt(4 * (pulsed_cols.len() as u16 + 1)));
        pwm.enable().write(|w| w.set_enable(true));

        for (channel, &row) in gpiote.iter().zip(pulsed_rows) {
            gpiote_regs.config(channel.0 as usize).write(|w| {
                let pin = rows[row as usize].id;
                w.set_mode(GpioteMode::Event);
                w.set_psel(pin % 32);
                w.set_port(pin >= 32);
                w.set_polarity(Polarity::LoToHi);
            });
            gpiote_regs.events_in(channel.0 as usize).write_value(0);
        }
        // The edge of the key at `pos`, on the GPIOTE channel of its input pin.
        let edge = |pos: &KeyPos| {
            let index = pulsed_rows.iter().position(|row| *row == pos.row).unwrap_or(0);
            address(gpiote_regs.events_in(gpiote[index].0 as usize))
        };

        // Every key counter starts at 1, so the first pulse without an edge already counts it to `MISSED_EDGE`.
        for timer in &KEY_COUNTERS[..keys.len()] {
            timer.tasks_clear().write_value(1);
            timer.tasks_start().write_value(1);
            timer.tasks_count().write_value(1);
        }
        // Every counter's interrupt is enabled below, so the event of a counter this watch doesn't use must go
        // too: one left by an earlier watch with more keys would end this watch at once.
        for timer in KEY_COUNTERS {
            timer.events_compare(0).write_value(0);
        }
        EDGE_COUNTER.cc(0).write_value(keys.len() as u32 + 1);
        EDGE_COUNTER.tasks_clear().write_value(1);
        EDGE_COUNTER.tasks_start().write_value(1);
        EDGE_COUNTER.events_compare(0).write_value(0);

        let mut used = 0;
        let mut link = |event: u32, task: u32, fork: u32| {
            let channel = ppi[used].0 as usize;
            used += 1;
            ppi_regs.ch(channel).eep().write_value(event);
            ppi_regs.ch(channel).tep().write_value(task);
            ppi_regs.fork(channel).tep().write_value(fork);
            1u32 << channel
        };
        let cycle = address(pac::RTC2.events_compare(0));
        let period_end = address(pwm.events_pwmperiodend());
        let sequence_end = address(pwm.events_stopped());
        let grouped = pulsed_cols.len() > 1;
        let group_task = |group: usize, enable: bool| {
            let tasks = ppi_regs.tasks_chg(groups[group].0 as usize);
            address(if enable { tasks.en() } else { tasks.dis() })
        };

        // Each cycle starts the sequence, a new edge count and the first output pin's group.
        let mut always = link(
            cycle,
            address(pwm.tasks_dma().seq(0).start()),
            address(pac::RTC2.tasks_clear()),
        );
        always |= link(
            cycle,
            address(EDGE_COUNTER.tasks_clear()),
            if grouped { group_task(0, true) } else { 0 },
        );
        for row in 0..pulsed_rows.len() {
            always |= link(
                address(gpiote_regs.events_in(gpiote[row].0 as usize)),
                address(EDGE_COUNTER.tasks_count()),
                0,
            );
        }
        // The end of the sequence counts every key: one that got its edge goes back to 1.
        for pair in KEY_COUNTERS[..keys.len()].chunks(2) {
            always |= link(
                sequence_end,
                address(pair[0].tasks_count()),
                pair.get(1).map_or(0, |timer| address(timer.tasks_count())),
            );
        }
        // During an output pin's period, the edges of its keys clear their counters, and the end of the period
        // hands over to the next output pin's group.
        let mut all_groups = 0;
        for (step, &col) in pulsed_cols.iter().enumerate() {
            let mut group = 0;
            for (key, timer) in keys.iter().zip(KEY_COUNTERS) {
                if key.col == col {
                    group |= link(edge(key), address(timer.tasks_clear()), 0);
                }
            }
            if !grouped {
                always |= group;
                break;
            }
            group |= if step + 1 < pulsed_cols.len() {
                link(period_end, group_task(step + 1, true), group_task(step, false))
            } else {
                link(period_end, group_task(step, false), 0)
            };
            ppi_regs
                .chg(groups[step].0 as usize)
                .write_value(pac::ppi::regs::Chg(group));
            all_groups |= group;
        }

        // Read an event back, so the cleared events have reached the timers before the NVIC drops the pending
        // interrupts.
        let _ = EDGE_COUNTER.events_compare(0).read();
        WOKE.store(false, Ordering::Relaxed);
        unpend_and_enable_interrupts();
        ppi_regs.chenclr().write_value(pac::ppi::regs::Chen(all_groups));
        ppi_regs.chenset().write_value(pac::ppi::regs::Chen(always));
        // The first pulses come at the end of the cycle, about a cycle after the CPU's scan.
        Self {
            rtc: stopped.start(),
            channels: always | all_groups,
            periods: pulsed_cols.len() as u32 + 1,
            gpiote,
        }
    }
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        let (pwm, ppi_regs) = (pac::PWM0, pac::PPI);
        // Disabling the channels first stops the loop, so a doubled COMPARE event can't start a sequence.
        ppi_regs.chenclr().write_value(pac::ppi::regs::Chen(self.channels));
        disable_interrupts();
        self.rtc.disable();
        self.rtc.clear();
        for timer in KEY_COUNTERS.into_iter().chain([EDGE_COUNTER]) {
            // Not STOP: a timer that is only stopped keeps drawing current (nRF52840 anomaly 78).
            timer.tasks_shutdown().write_value(1);
        }
        // Let a running sequence finish, then give the output pins back to GPIO.
        cortex_m::asm::delay(self.periods * PWM_PERIOD_DELAY);
        pwm.enable().write(|w| w.set_enable(false));
        for out in 0..4 {
            pwm.psel()
                .out(out)
                .write(|w| w.set_connect(pac::shared::vals::Connect::Disconnected));
        }
        for channel in self.gpiote {
            pac::GPIOTE
                .config(channel.0 as usize)
                .write(|w| w.set_mode(GpioteMode::Disabled));
        }
    }
}

/// The address PPI knows an event or task register by.
fn address<T: Copy, A: Access>(reg: Reg<T, A>) -> u32 {
    reg.as_ptr() as u32
}

/// RTC2, the cycle clock: CC0 starts the PWM sequence and clears RTC2 through PPI. A CPU access to a running RTC
/// can fire a COMPARE event twice (nRF52840 anomaly 179), so the compare is set once in [`Clock::new`] and a watch
/// only starts a [`Stopped`] clock.
struct Clock(Rtc<'static>);

impl Clock {
    /// The scan interval in ticks of 30.5 µs, rounded down.
    const INTERVAL_TICKS: u32 = (MATRIX_SCAN_INTERVAL_US as u64 * 32_768 / 1_000_000) as u32;
    /// The compare is written at a count of 0, and a compare written as the count or the count + 1 may not fire.
    const MIN_CYCLE_TICKS: u32 = 4;
    /// The interval, raised to the minimum of 122 µs: a shorter scan interval is watched at that rate.
    const CYCLE_TICKS: u32 = if Self::INTERVAL_TICKS < Self::MIN_CYCLE_TICKS {
        Self::MIN_CYCLE_TICKS
    } else {
        Self::INTERVAL_TICKS
    };
    /// A CLEAR from PPI lands one tick late, so the cycle lasts `CYCLE_TICKS`.
    const SEQUENCE_START: u32 = Self::CYCLE_TICKS - 1;
    /// STOP, CLEAR and START take effect up to ~46 µs late: 62 µs at 64 MHz.
    const TASK_DELAY_CYCLES: u32 = 62 * 64;

    fn new(rtc: Peri<'static, peripherals::RTC2>) -> Self {
        // Prescaler 0 always fits; `let else` avoids pulling in `core::fmt`.
        let Ok(mut rtc) = Rtc::new(rtc, 0) else { unreachable!() };
        // `PwmMatrixDriver::new` checks that it fits.
        let _ = rtc.set_compare(CompareChannel::_0, Self::SEQUENCE_START);
        // PPI takes CC0's event; no interrupt is needed.
        rtc.enable_event(rtc::Interrupt::Compare0);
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
    fn start(self) -> &'a mut Rtc<'static> {
        self.0.enable();
        self.0
    }
}

fn unpend_and_enable_interrupts() {
    typelevel::TIMER1::unpend();
    typelevel::TIMER2::unpend();
    typelevel::TIMER3::unpend();
    typelevel::TIMER4::unpend();
    // Safety: the handlers only mask their interrupt and wake the matrix task.
    unsafe {
        typelevel::TIMER1::enable();
        typelevel::TIMER2::enable();
        typelevel::TIMER3::enable();
        typelevel::TIMER4::enable();
    }
}

fn disable_interrupts() {
    typelevel::TIMER1::disable();
    typelevel::TIMER2::disable();
    typelevel::TIMER3::disable();
    typelevel::TIMER4::disable();
}

static WAKER: AtomicWaker = AtomicWaker::new();
/// Set by the counters' interrupts, so the task never reads a running counter to find out why it woke.
static WOKE: AtomicBool = AtomicBool::new(false);

/// Wakes the matrix when a counter reaches its compare: a pressed key missed its edge, or another key made one.
pub struct PwmInterruptHandler;

macro_rules! impl_handler {
    ($($timer:ident),*) => {$(
        impl Handler<typelevel::$timer> for PwmInterruptHandler {
            unsafe fn on_interrupt() {
                // The event stays set: the next watch clears it.
                typelevel::$timer::disable();
                WOKE.store(true, Ordering::Relaxed);
                WAKER.wake();
            }
        }
    )*};
}
impl_handler!(TIMER1, TIMER2, TIMER3, TIMER4);

pub struct PwmInputPin {
    pin: Input<'static, Async>,
    id: u8,
}

impl PwmInputPin {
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

pub struct PwmOutputPin {
    pin: Output<'static>,
    id: u8,
}

impl PwmOutputPin {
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
