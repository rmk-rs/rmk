//! Minimal CH582 board support over `ch5xx-metapac` and `wchble`.
//!
//! Configures the 60 MHz HSE PLL, provides a division-free 64-bit SysTick clock
//! shared by `wchble` and `embassy-time`, implements `embedded-hal` GPIO pins,
//! wraps `Ch583DataFlash` as a 1 KiB-sector `NorFlash`, and seeds BLE entropy
//! from the internal temperature ADC.

use core::cell::Cell;
use core::convert::Infallible;
use core::task::Waker;

use ch5xx_metapac as pac;
use critical_section::Mutex;
use embassy_time_driver::Driver;
use embedded_hal::digital::{ErrorType, InputPin, OutputPin};
use embedded_storage::nor_flash::{
    ErrorType as FlashErrorType, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};
use wchble::hci::SoftRunner;
use wchble::rand::EntropyPool;
use wchble::rf::family::ch583::Ch583DataFlash;
use wchble::storage::{FlashError, FlashRegion};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};

/// 480 MHz PLL / 8 = 60 MHz system clock (matches WCH `CLK_SOURCE_PLL_60MHz`).
pub const SYSCLK_HZ: u32 = 60_000_000;

/// Switch CH582 from reset clock (32 MHz / 5) to 60 MHz HSE PLL and start SysTick.
pub fn init_clock_60mhz() {
    unsafe {
        with_safe_access(|| {
            pac::SYSTEM_CONTROL.xt32m_tune().modify(|w| w.set_xt32m_c_load(4));
        });
        critical_section::with(|_| {
            // CLK_SYS_MOD = 0b01 (PLL) << 6 | div = 8 -> 0x48; flash timing = 0x52 for 60 MHz.
            ch58x_clock_switch((1 << 6) | 8, 0x52, 1);
        });

        pac::SYSTICK.sr().modify(|w| w.set_cntif(false));
        pac::SYSTICK.cntl().write(|w| w.set_cntl(0));
        pac::SYSTICK.cnth().write(|w| w.set_cnth(0));
        pac::SYSTICK.ctlr().modify(|w| {
            w.set_mode(false);
            w.set_stclk(true);
            w.set_stie(false);
            w.set_ste(true);
        });
    }
    init_time_driver();
}

#[inline(always)]
pub unsafe fn with_safe_access(f: impl FnOnce()) {
    critical_section::with(|_| {
        pac::SYSTEM_CONTROL
            .safe_access_sig()
            .write(|w| w.set_safe_access_sig(0x57));
        pac::SYSTEM_CONTROL
            .safe_access_sig()
            .write(|w| w.set_safe_access_sig(0xA8));
        f();
        pac::SYSTEM_CONTROL
            .safe_access_sig()
            .write(|w| w.set_safe_access_sig(0x00));
    });
}

#[unsafe(link_section = ".highcode")]
#[inline(never)]
unsafe fn ch58x_clock_switch(clock: u32, flash: u32, pll: u32) {
    unsafe {
        core::arch::asm!(
            "li {base}, 0x40001000",
            "li {sig1}, 0x57",
            "li {sig2}, 0xa8",
            "fence.i", "sb {sig1}, 64({base})", "sb {sig2}, 64({base})", "fence.i",
            "lbu {tmp}, 75({base})", "andi {tmp}, {tmp}, -33", "sb {tmp}, 75({base})",
            "sb zero, 64({base})", "fence.i",
            "lbu {tmp}, 10({base})", "andi {count}, {tmp}, 4", "bnez {count}, 3f",
            "ori {tmp}, {tmp}, 4",
            "fence.i", "sb {sig1}, 64({base})", "sb {sig2}, 64({base})", "fence.i",
            "sb {tmp}, 10({base})", "sb zero, 64({base})", "fence.i",
            "li {count}, 1200", "2:", "nop", "nop", "addi {count}, {count}, -1", "bnez {count}, 2b",
            "3:",
            "beqz {pll}, 5f", "lbu {tmp}, 10({base})", "andi {count}, {tmp}, 16", "bnez {count}, 5f",
            "ori {tmp}, {tmp}, 16",
            "fence.i", "sb {sig1}, 64({base})", "sb {sig2}, 64({base})", "fence.i",
            "sb {tmp}, 10({base})", "sb zero, 64({base})", "fence.i",
            "li {count}, 2000", "4:", "nop", "nop", "addi {count}, {count}, -1", "bnez {count}, 4b",
            "5:",
            "fence.i", "sb {sig1}, 64({base})", "sb {sig2}, 64({base})", "fence.i",
            "sh {clock}, 8({base})", "nop", "nop", "nop", "nop",
            "sb zero, 64({base})", "fence.i",
            "fence.i", "sb {sig1}, 64({base})", "sb {sig2}, 64({base})", "fence.i",
            "addi {tmp}, {base}, 2047", "sb {flash}, 8({tmp})", "sb zero, 64({base})", "fence.i",
            "fence.i", "sb {sig1}, 64({base})", "sb {sig2}, 64({base})", "fence.i",
            "lbu {tmp}, 75({base})", "ori {tmp}, {tmp}, 128", "sb {tmp}, 75({base})",
            "sb zero, 64({base})", "fence.i",
            clock = in(reg) clock,
            flash = in(reg) flash,
            pll = in(reg) pll,
            base = out(reg) _,
            sig1 = out(reg) _,
            sig2 = out(reg) _,
            tmp = out(reg) _,
            count = out(reg) _,
            options(nostack),
        );
    }
}

// --- Monotonic SysTick clock & embassy-time driver (no 64-bit division) ---

#[derive(Clone, Copy)]
struct SharedClock {
    ticks: ExtendingTicks,
    rate: TickRate,
    us: u64,
    last_us32: u32,
}

impl SharedClock {
    fn sample_us(&mut self, cnt: u32) -> u64 {
        let elapsed = self.ticks.sample(cnt);
        let now32 = self.rate.micros(elapsed);
        let delta = now32.wrapping_sub(self.last_us32);
        self.last_us32 = now32;
        self.us = self.us.wrapping_add(u64::from(delta));
        self.us
    }
}

static CLOCK: Mutex<Cell<Option<SharedClock>>> = Mutex::new(Cell::new(None));

fn init_time_driver() {
    let initial = pac::SYSTICK.cntl().read().cntl();
    let rate = TickRate::new(SYSCLK_HZ).expect("valid sysclk");
    critical_section::with(|cs| {
        CLOCK.borrow(cs).set(Some(SharedClock {
            ticks: ExtendingTicks::new(initial),
            rate,
            us: 0,
            last_us32: 0,
        }));
    });
}

/// Live 64-bit monotonic microsecond timestamp derived from SysTick without
/// 64-bit division.
pub fn now_us_u64() -> u64 {
    critical_section::with(|cs| {
        let cell = CLOCK.borrow(cs);
        let mut clock = cell.get().expect("init_clock_60mhz must run first");
        let us = clock.sample_us(pac::SYSTICK.cntl().read().cntl());
        cell.set(Some(clock));
        us
    })
}

/// `wchble::time::InstantUs` view over the shared SysTick clock.
#[derive(Clone, Copy, Default)]
pub struct SysTickClock;

impl InstantUs for SysTickClock {
    fn now_us(&self) -> u32 {
        now_us_u64() as u32
    }

    fn delay_us(&self, us: u32) {
        let start = now_us_u64();
        while now_us_u64().wrapping_sub(start) < u64::from(us) {
            core::hint::spin_loop();
        }
    }
}

struct SysTickTimeDriver;

impl Driver for SysTickTimeDriver {
    fn now(&self) -> u64 {
        now_us_u64()
    }

    fn schedule_wake(&self, _at: u64, _waker: &Waker) {
        // Cooperative polling via `wchble`'s `IdleHook` avoids timer IRQs
        // that could jitter BLE T_IFS windows.
    }
}

embassy_time_driver::time_driver_impl!(static TIME_DRIVER: SysTickTimeDriver = SysTickTimeDriver);

// --- GPIO pins for RMK's Matrix ---

#[allow(dead_code)]
#[derive(Clone, Copy)]
pub enum Port {
    A,
    B,
}

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pull {
    None,
    Up,
    Down,
}

#[allow(dead_code)]
pub struct WchInput {
    port: Port,
    pin: usize,
}

#[allow(dead_code)]
impl WchInput {
    pub fn new(port: Port, pin: usize, pull: Pull) -> Self {
        let gpio = pac::GPIO;
        match port {
            Port::A => {
                gpio.pa_dir().modify(|w| w.set_pa_dir(pin, false));
                gpio.pa_pu().modify(|w| w.set_pa_pu(pin, pull == Pull::Up));
                gpio.pa_pd_drv().modify(|w| w.set_pa_pd_drv(pin, pull == Pull::Down));
            }
            Port::B => {
                gpio.pb_dir().modify(|w| w.set_pb_dir(pin, false));
                gpio.pb_pu().modify(|w| w.set_pb_pu(pin, pull == Pull::Up));
                gpio.pb_pd_drv().modify(|w| w.set_pb_pd_drv(pin, pull == Pull::Down));
            }
        }
        Self { port, pin }
    }
}

impl ErrorType for WchInput {
    type Error = Infallible;
}

impl InputPin for WchInput {
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        let high = match self.port {
            Port::A => pac::GPIO.pa_pin().read().pa_pin(self.pin),
            Port::B => pac::GPIO.pb_pin().read().pb_pin(self.pin),
        };
        Ok(high)
    }

    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(!self.is_high()?)
    }
}

#[allow(dead_code)]
pub struct WchOutput {
    port: Port,
    pin: usize,
}

#[allow(dead_code)]
impl WchOutput {
    pub fn new(port: Port, pin: usize, initial_high: bool) -> Self {
        let mut out = Self { port, pin };
        let _ = if initial_high { out.set_high() } else { out.set_low() };
        let gpio = pac::GPIO;
        match port {
            Port::A => {
                gpio.pa_pu().modify(|w| w.set_pa_pu(pin, false));
                gpio.pa_pd_drv().modify(|w| w.set_pa_pd_drv(pin, false));
                gpio.pa_dir().modify(|w| w.set_pa_dir(pin, true));
            }
            Port::B => {
                gpio.pb_pu().modify(|w| w.set_pb_pu(pin, false));
                gpio.pb_pd_drv().modify(|w| w.set_pb_pd_drv(pin, false));
                gpio.pb_dir().modify(|w| w.set_pb_dir(pin, true));
            }
        }
        out
    }
}

impl ErrorType for WchOutput {
    type Error = Infallible;
}

impl OutputPin for WchOutput {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        match self.port {
            Port::A => pac::GPIO.pa_clr().write(|w| w.set_pa_clr(self.pin, true)),
            Port::B => pac::GPIO.pb_clr().write(|w| w.set_pb_clr(self.pin, true)),
        }
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Self::Error> {
        match self.port {
            Port::A => pac::GPIO.pa_out().modify(|w| w.set_pa_out(self.pin, true)),
            Port::B => pac::GPIO.pb_out().modify(|w| w.set_pb_out(self.pin, true)),
        }
        Ok(())
    }
}

// --- DataFlash NorFlash adapter for RMK Storage ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFlashError {
    OutOfBounds,
    NotAligned,
    Flash(FlashError),
}

impl NorFlashError for DataFlashError {
    fn kind(&self) -> NorFlashErrorKind {
        match self {
            Self::OutOfBounds | Self::Flash(FlashError::OutOfRange) => NorFlashErrorKind::OutOfBounds,
            Self::NotAligned => NorFlashErrorKind::NotAligned,
            Self::Flash(_) => NorFlashErrorKind::Other,
        }
    }
}

/// Adapts CH582's 32 KiB DataFlash (`Ch583DataFlash`, 256-byte physical pages) to
/// `embedded_storage::nor_flash::NorFlash` with 1 KiB logical erase sectors.
pub struct Ch582DataFlash(Ch583DataFlash);

impl Ch582DataFlash {
    pub const fn new() -> Self {
        Self(Ch583DataFlash)
    }

    const CAPACITY: usize = 32 * 1024;
    const HW_PAGE: u32 = 256;
    const LOGICAL_SECTOR: usize = 1024;
}

impl FlashErrorType for Ch582DataFlash {
    type Error = DataFlashError;
}

impl ReadNorFlash for Ch582DataFlash {
    const READ_SIZE: usize = 1;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(offset, bytes).map_err(DataFlashError::Flash)
    }

    fn capacity(&self) -> usize {
        Self::CAPACITY
    }
}

impl NorFlash for Ch582DataFlash {
    const WRITE_SIZE: usize = 1;
    const ERASE_SIZE: usize = Self::LOGICAL_SECTOR;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        if from > to || to as usize > Self::CAPACITY {
            return Err(DataFlashError::OutOfBounds);
        }
        if !(from as usize).is_multiple_of(Self::LOGICAL_SECTOR) || !(to as usize).is_multiple_of(Self::LOGICAL_SECTOR)
        {
            return Err(DataFlashError::NotAligned);
        }
        let mut page = from;
        while page < to {
            self.0.erase(page).map_err(DataFlashError::Flash)?;
            page += Self::HW_PAGE;
        }
        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if (bytes.as_ptr() as usize) >= 0x2000_0000 {
            return self.0.program(offset, bytes).map_err(DataFlashError::Flash);
        }
        let mut off = offset;
        for chunk in bytes.chunks(32) {
            let mut ram = [0u8; 32];
            ram[..chunk.len()].copy_from_slice(chunk);
            self.0
                .program(off, &ram[..chunk.len()])
                .map_err(DataFlashError::Flash)?;
            off += chunk.len() as u32;
        }
        Ok(())
    }
}

// --- Entropy seeding for wchble controller + RMK host RNG ---

#[inline(never)]
pub fn seed_ble_entropy(soft: &mut SoftRunner) -> [u8; 32] {
    let mut pool = EntropyPool::new();
    let adc = pac::ADC;

    pac::TOUCHKEY.cfg().modify(|w| w.set_pwr_on(false));
    adc.tem_sensor().write(|w| w.set_tem_sen_pwr_on(true));
    adc.channel().write(|w| w.set_ch_inx(15));
    adc.cfg().write(|w| {
        w.set_power_on(true);
        w.set_buf_en(false);
        w.set_diff_en(true);
        w.set_pga_gain(3);
        w.set_clk_div(0);
    });

    for _ in 0..128 {
        adc.convert().modify(|w| w.set_start(true));
        while adc.convert().read().start() {
            core::hint::spin_loop();
        }
        adc.convert().modify(|w| w.set_start(true));
        while adc.convert().read().start() {
            core::hint::spin_loop();
        }
        pool.add_sample(u32::from(adc.data().read().data()));
        pool.add_sample(pac::SYSTICK.cntl().read().cntl());
    }

    adc.cfg().modify(|w| w.set_power_on(false));
    adc.tem_sensor().write(|w| w.set_tem_sen_pwr_on(false));

    let seed = pool.seed();
    let _ = soft.set_entropy_seed(&seed);

    let mut host_seed = [0u8; 32];
    soft.fill_random(&mut host_seed);
    host_seed
}
