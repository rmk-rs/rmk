//! nRF52840 [`WatchedMatrixDriver`] for col2row matrices: while up to [`MAX_KEYS`] keys read pressed, hardware
//! samples them and the CPU sleeps. More keys are polled.
//!
//! Every cycle of `matrix_scan_interval_us` (rounded up to ticks of 30.5 µs), RTC2 starts a PWM sequence that pulses
//! the pressed keys' output pins one after another, one PWM period of 8 µs each. A PPI group per key routes the input
//! edges of its period:
//!
//! - Each pressed key has a counter. The edge of its own pulse clears it and the end of the sequence counts it, so
//!   it only reaches 2 when a pulse finds the key's input pin LOW or already HIGH.
//! - An edge on a pressed key's input pin in the period of a key that isn't on it is another key that closed. It
//!   counts one more counter, which wakes the CPU at once. Such edges can't be counted against the expected ones: two
//!   input pins that rise together trigger the same task at once, which counts them as one.
//!
//! Every other output pin stays HIGH, so a key that closes on any other input pin raises it and wakes the CPU
//! through GPIO.
//!
//! The PPI routes are set up once. A watch only chooses the pins of its keys.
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
use embassy_nrf::rtc::Rtc;
use embassy_nrf::{Peri, pac, peripherals};
use embassy_sync::waitqueue::AtomicWaker;
use embassy_time::Timer;
use futures::future::Either;
use heapless::Vec;
use rmk_types::key_position::KeyPos;

use super::{KeyStates, WatchedMatrixDriver, WatcherFull};
use crate::MATRIX_SCAN_INTERVAL_US;

/// The most keys the hardware watches together: one counter each.
pub const MAX_KEYS: usize = 3;
/// PPI channels the driver takes: four for the cycle and three per key.
pub const PPI_CHANNELS: usize = 13;

/// The counters of the pressed keys.
const KEY_COUNTERS: [TimerRegs; MAX_KEYS] = [pac::TIMER1, pac::TIMER2, pac::TIMER3];
/// Counts the edges that no pressed key makes.
const STRAY_COUNTER: TimerRegs = pac::TIMER4;
/// A key counter is cleared by the key's edge and counted once a cycle.
const MISSED_EDGE: u32 = 2;

/// The PWM counts at 1 MHz.
const PWM_PRESCALER: Prescaler = Prescaler::Div16;
/// A period of 8 µs per key.
const PWM_TOP: u16 = 8;
/// The output pin is LOW for the first 6 µs of its period, letting the input pins discharge, and HIGH for the last 2 µs.
const PWM_PULSE: u16 = 6;
/// A compare the counter never reaches: LOW for the whole period.
const PWM_IDLE: u16 = PWM_TOP;
/// A period per pressed key, then one in which every pin idles: a stopped PWM holds the levels of its last period.
const SEQUENCE_LEN: usize = 4 * (MAX_KEYS + 1);
/// A PWM period with a margin for the sequence's start, in iterations of `asm::delay`: these take at least 3 CPU
/// cycles each, so at least 10 µs at 64 MHz.
const PWM_PERIOD_DELAY: u32 = 10 * 64 / 3 + 1;

/// The scan interval in RTC2 ticks of 30.5 µs. Two ticks fit the longest sequence, 32 µs.
const CYCLE_TICKS: u32 = {
    let ticks = (MATRIX_SCAN_INTERVAL_US as u64 * 32_768).div_ceil(1_000_000) as u32;
    if ticks < 2 { 2 } else { ticks }
};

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
    routes: Routes,
    /// The PWM sequence: a period per pressed key and an idle one, a compare per PWM channel.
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
                CYCLE_TICKS <= 1 << 12,
                "the PWM matrix's cycle must fit RTC2's prescaler"
            );
        }
        // RTC2 never stops, because that takes up to 46 µs, which a key change would have to wait for. Its tick event is
        // on only during a watch.
        // `let else` avoids pulling in `core::fmt`.
        let Ok(mut rtc) = Rtc::new(rtc, CYCLE_TICKS - 1) else {
            unreachable!()
        };
        rtc.enable();
        let pwm = pac::PWM0;
        pwm.prescaler().write(|w| w.set_prescaler(PWM_PRESCALER));
        pwm.countertop().write(|w| w.set_countertop(PWM_TOP));
        pwm.decoder().write(|w| w.set_load(Load::Individual));
        // REFRESH resets to 1, which plays every period twice.
        pwm.dma().seq(0).refresh().write_value(pac::pwm::regs::Refresh(0));
        pwm.dma().seq(0).enddelay().write_value(pac::pwm::regs::Enddelay(0));
        pwm.shorts().write(|w| w.set_seqend0_stop(true));
        for timer in KEY_COUNTERS.into_iter().chain([STRAY_COUNTER]) {
            timer.mode().write(|w| w.set_mode(TimerMode::LowPowerCounter));
            timer.cc(0).write_value(MISSED_EDGE);
        }
        STRAY_COUNTER.cc(0).write_value(1);
        STRAY_COUNTER.intenset().write(|w| w.set_compare(0, true));
        // MPSL owns priorities 0 and 1: these only wake the matrix task.
        typelevel::TIMER1::set_priority(Priority::P3);
        typelevel::TIMER2::set_priority(Priority::P3);
        typelevel::TIMER3::set_priority(Priority::P3);
        typelevel::TIMER4::set_priority(Priority::P3);
        Self {
            rows,
            cols,
            routes: Routes::new(ppi, groups, gpiote),
            sequence: [PWM_IDLE; SEQUENCE_LEN],
        }
    }

    /// Wait until an input pin that isn't `pulsed` goes HIGH. The pulsed input pins rise every cycle.
    async fn wait_for_unpulsed_high(rows: &mut [PwmInputPin; ROW], pulsed: &[KeyPos]) {
        let mut row = 0;
        select_array(rows.each_mut().map(|row_pin| {
            let is_pulsed = pulsed.iter().any(|key| key.row == row);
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
        let mut pulsed: Vec<KeyPos, MAX_KEYS> = Vec::new();
        let mut debounce_left: Option<u16> = None;
        for (pos, key) in keys.needing_watch() {
            if key.active() {
                pulsed.push(pos).map_err(|_| WatcherFull)?;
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
            if !pulsed.iter().any(|key| key.col == col as u8) {
                col_pin.set_high();
            }
        }
        if pulsed.is_empty() {
            select(Self::wait_for_unpulsed_high(&mut self.rows, &[]), debounce_end).await;
            return Ok(());
        }

        // The guard stops the hardware in reverse order of its start, and gives the pins back to GPIO.
        let _watch = Watch::start(&pulsed, &self.rows, &self.cols, &self.routes, &mut self.sequence);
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
            Self::wait_for_unpulsed_high(&mut self.rows, &pulsed),
            debounce_end,
        )
        .await;
        Ok(())
    }
}

/// The PPI routes of a cycle, which are the same for every watch. The `n`th pressed key has the `n`th period of the
/// sequence, and the `n`th counter and group.
struct Routes {
    gpiote: [GpioteChannel; MAX_KEYS],
    groups: [PpiGroup; MAX_KEYS],
    /// The channel in each key's group that clears the key's counter.
    key_edges: [usize; MAX_KEYS],
    /// The channels each key's group always has.
    keys: [u32; MAX_KEYS],
    /// The channel that counts the edges of each GPIOTE channel as strays.
    strays: [u32; MAX_KEYS],
    all_strays: u32,
    /// The channels that are on during the whole watch.
    always: u32,
    /// The channels that the groups turn on and off.
    grouped: u32,
}

impl Routes {
    fn new(ppi: [PpiChannel; PPI_CHANNELS], groups: [PpiGroup; MAX_KEYS], gpiote: [GpioteChannel; MAX_KEYS]) -> Self {
        let (pwm, ppi_regs) = (pac::PWM0, pac::PPI);
        let link = |channel: &PpiChannel, event: u32, task: u32, fork: u32| {
            let channel = channel.0 as usize;
            ppi_regs.ch(channel).eep().write_value(event);
            ppi_regs.ch(channel).tep().write_value(task);
            ppi_regs.fork(channel).tep().write_value(fork);
            1u32 << channel
        };
        let cycle = address(pac::RTC2.events_tick());
        let sequence_end = address(pwm.events_stopped());
        let group_tasks = |key: usize| ppi_regs.tasks_chg(groups[key].0 as usize);
        let count = |key: usize| address(KEY_COUNTERS[key].tasks_count());

        // Each cycle starts the sequence and turns on the first key's group.
        let mut always = link(&ppi[0], cycle, address(pwm.tasks_dma().seq(0).start()), 0);
        always |= link(&ppi[1], cycle, address(group_tasks(0).en()), 0);
        // The end of the sequence counts every key: one that got its edge goes back to 1.
        always |= link(&ppi[2], sequence_end, count(0), count(1));
        always |= link(&ppi[3], sequence_end, count(2), 0);
        let mut key_edges = [0; MAX_KEYS];
        let mut keys = [0; MAX_KEYS];
        let mut strays = [0; MAX_KEYS];
        for (key, ppi) in ppi[4..].as_chunks::<3>().0.iter().enumerate() {
            let edge = address(pac::GPIOTE.events_in(gpiote[key].0 as usize));
            // During a key's period its edge clears its counter, and the end of the period hands over to the next
            // key's group. A channel in both groups stays on.
            let next = if key + 1 < MAX_KEYS {
                address(group_tasks(key + 1).en())
            } else {
                0
            };
            keys[key] = link(&ppi[0], edge, address(KEY_COUNTERS[key].tasks_clear()), 0)
                | link(
                    &ppi[1],
                    address(pwm.events_pwmperiodend()),
                    address(group_tasks(key).dis()),
                    next,
                );
            key_edges[key] = ppi[0].0 as usize;
            strays[key] = link(&ppi[2], edge, address(STRAY_COUNTER.tasks_count()), 0);
        }
        let all_strays = strays.iter().fold(0, |all, stray| all | stray);
        Self {
            gpiote,
            groups,
            key_edges,
            keys,
            strays,
            all_strays,
            always,
            grouped: keys.iter().fold(all_strays, |all, key| all | key),
        }
    }
}

/// A running watch. Dropping it stops the hardware and gives the pins back to GPIO.
#[must_use]
struct Watch<'a> {
    routes: &'a Routes,
}

impl<'a> Watch<'a> {
    fn start<const ROW: usize, const COL: usize>(
        keys: &[KeyPos],
        rows: &[PwmInputPin; ROW],
        cols: &[PwmOutputPin; COL],
        routes: &'a Routes,
        sequence: &mut [u16; SEQUENCE_LEN],
    ) -> Self {
        let (pwm, ppi_regs, gpiote_regs) = (pac::PWM0, pac::PPI, pac::GPIOTE);

        sequence.fill(PWM_IDLE);
        // In a key's period, every edge is a stray but those of the keys on the same output pin.
        let mut groups = routes.keys;
        for group in &mut groups[..keys.len()] {
            *group |= routes.all_strays;
        }
        for (index, key) in keys.iter().enumerate() {
            // A pin takes only one PWM or GPIOTE channel: that of the first key on it.
            let out = keys.iter().position(|other| other.col == key.col).unwrap_or(index);
            if out == index {
                pwm.psel().out(out).write(|w| {
                    let pin = cols[key.col as usize].id;
                    w.set_pin(pin % 32);
                    w.set_port(pin >= 32);
                    w.set_connect(pac::shared::vals::Connect::Connected);
                });
            }
            sequence[4 * index + out] = PWM_PULSE;

            let input = keys.iter().position(|other| other.row == key.row).unwrap_or(index);
            let channel = routes.gpiote[input].0 as usize;
            if input == index {
                gpiote_regs.config(channel).write(|w| {
                    let pin = rows[key.row as usize].id;
                    w.set_mode(GpioteMode::Event);
                    w.set_psel(pin % 32);
                    w.set_port(pin >= 32);
                    w.set_polarity(Polarity::LoToHi);
                });
            }
            ppi_regs
                .ch(routes.key_edges[index])
                .eep()
                .write_value(address(gpiote_regs.events_in(channel)));
            for (group, other) in groups.iter_mut().zip(keys) {
                if other.col == key.col {
                    *group &= !routes.strays[input];
                }
            }

            // The counter starts at 1, so the first pulse without an edge already counts it to `MISSED_EDGE`.
            let timer = KEY_COUNTERS[index];
            timer.tasks_clear().write_value(1);
            timer.tasks_start().write_value(1);
            timer.tasks_count().write_value(1);
            timer.events_compare(0).write_value(0);
            timer.intenset().write(|w| w.set_compare(0, true));
        }
        // A counter counts even when it isn't started.
        for timer in &KEY_COUNTERS[keys.len()..] {
            timer.intenclr().write(|w| w.set_compare(0, true));
        }
        for (group, channels) in routes.groups.iter().zip(groups) {
            ppi_regs
                .chg(group.0 as usize)
                .write_value(pac::ppi::regs::Chg(channels));
        }
        STRAY_COUNTER.tasks_clear().write_value(1);
        STRAY_COUNTER.tasks_start().write_value(1);
        STRAY_COUNTER.events_compare(0).write_value(0);
        pwm.dma().seq(0).ptr().write_value(sequence.as_ptr() as u32);
        pwm.dma()
            .seq(0)
            .maxcnt()
            .write(|w| w.set_maxcnt(4 * (keys.len() as u16 + 1)));
        pwm.enable().write(|w| w.set_enable(true));

        // Read an event back, so the cleared events have reached the timers before the NVIC drops the pending
        // interrupts.
        let _ = STRAY_COUNTER.events_compare(0).read();
        WOKE.store(false, Ordering::Relaxed);
        unpend_and_enable_interrupts();
        ppi_regs.chenclr().write_value(pac::ppi::regs::Chen(routes.grouped));
        pac::RTC2.evtenset().write(|w| w.set_tick(true));
        ppi_regs.chenset().write_value(pac::ppi::regs::Chen(routes.always));
        // The first pulses come at the next tick, up to a cycle after the CPU's scan.
        Self { routes }
    }
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        let (pwm, ppi_regs) = (pac::PWM0, pac::PPI);
        // From here on no tick starts a sequence.
        ppi_regs
            .chenclr()
            .write_value(pac::ppi::regs::Chen(self.routes.always | self.routes.grouped));
        pwm.tasks_stop().write_value(1);
        pac::RTC2.evtenclr().write(|w| w.set_tick(true));
        disable_interrupts();
        for timer in KEY_COUNTERS.into_iter().chain([STRAY_COUNTER]) {
            // Not STOP: a timer that is only stopped keeps drawing current (nRF52840 anomaly 78).
            timer.tasks_shutdown().write_value(1);
        }
        // A running sequence stops at the end of its period. Then give the output pins back to GPIO.
        cortex_m::asm::delay(PWM_PERIOD_DELAY);
        pwm.enable().write(|w| w.set_enable(false));
        for out in 0..4 {
            pwm.psel()
                .out(out)
                .write(|w| w.set_connect(pac::shared::vals::Connect::Disconnected));
        }
        for channel in &self.routes.gpiote {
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
