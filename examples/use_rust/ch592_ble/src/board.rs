//! Minimal CH592 board support over `ch5xx-metapac` and `wchble`.
//!
//! Configures the 60 MHz HSE PLL (matching `ch5xx-hal`'s CH592 `rcc::set_config`
//! sequence), provides a division-free 64-bit SysTick clock shared by `wchble`
//! and `embassy-time`, implements `embedded-hal` GPIO pins and a 1 KiB-sector
//! ISP592 DataFlash `NorFlash`, and seeds BLE entropy from the internal
//! temperature ADC.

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
use wchble::time::{ExtendingTicks, InstantUs, TickRate};

/// 480 MHz PLL / 8 = 60 MHz system clock.
pub const SYSCLK_HZ: u32 = 60_000_000;

/// Switch CH592 from reset clock (32 MHz / 5) to 60 MHz HSE PLL and start SysTick.
pub fn init_clock_60mhz() {
    unsafe {
        with_safe_access(|| {
            pac::SYSTEM_CONTROL.pll_config().modify(|w| w.0 &= !(1 << 5));
        });
        with_safe_access(|| {
            pac::SYSTEM_CONTROL.xt32m_tune().modify(|w| w.set_xt32m_c_load(4));
        });
        with_safe_access(|| {
            pac::SYS.clk_cfg().write(|w| {
                w.set_clk_pll_div(8);
                w.set_clk_sys_mod(0b01);
                w.set_xt_32m_pwr_en(true);
                w.set_pll_pwr_en(true);
            });
        });
        for _ in 0..64 {
            core::hint::spin_loop();
        }
        // CH592A (QFN28, chip id 9) needs flash timing 0x53; other CH592 dies use 0x52.
        let rom_cfg = core::ptr::read_volatile(0x0007_F010 as *const u32);
        let flash_cfg = if rom_cfg & 0xFF == 9 { 0x53 } else { 0x52 };
        with_safe_access(|| {
            pac::FLASHROM.cfg().write_value(flash_cfg);
        });
        with_safe_access(|| {
            pac::SYSTEM_CONTROL.pll_config().modify(|w| w.0 |= 1 << 7);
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
        unsafe { core::arch::asm!("fence.i", options(nomem, nostack)) };
        pac::SYSTEM_CONTROL
            .safe_access_sig()
            .write(|w| w.set_safe_access_sig(0x57));
        pac::SYSTEM_CONTROL
            .safe_access_sig()
            .write(|w| w.set_safe_access_sig(0xA8));
        unsafe { core::arch::asm!("fence.i", options(nomem, nostack)) };
        f();
        pac::SYSTEM_CONTROL
            .safe_access_sig()
            .write(|w| w.set_safe_access_sig(0x00));
        unsafe { core::arch::asm!("fence.i", options(nomem, nostack)) };
    });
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

pub fn now_us_u64() -> u64 {
    critical_section::with(|cs| {
        let cell = CLOCK.borrow(cs);
        let mut clock = cell.get().expect("init_clock_60mhz must run first");
        let us = clock.sample_us(pac::SYSTICK.cntl().read().cntl());
        cell.set(Some(clock));
        us
    })
}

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

    fn schedule_wake(&self, _at: u64, _waker: &Waker) {}
}

embassy_time_driver::time_driver_impl!(static TIME_DRIVER: SysTickTimeDriver = SysTickTimeDriver);

// --- GPIO pins for RMK's Matrix ---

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

pub struct WchInput {
    port: Port,
    pin: usize,
}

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

pub struct WchOutput {
    port: Port,
    pin: usize,
}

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

// --- ISP592 32 KiB DataFlash NorFlash adapter (1 KiB logical sectors) ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFlashError {
    OutOfBounds,
    NotAligned,
    Timeout,
}

impl NorFlashError for DataFlashError {
    fn kind(&self) -> NorFlashErrorKind {
        match self {
            Self::OutOfBounds => NorFlashErrorKind::OutOfBounds,
            Self::NotAligned => NorFlashErrorKind::NotAligned,
            Self::Timeout => NorFlashErrorKind::Other,
        }
    }
}

mod isp592 {
    const FLASH_DATA: usize = 0x4000_1804;
    const FLASH_CTRL: usize = 0x4000_1806;
    const SAFE_ACCESS_SIG: usize = 0x4000_1040;
    const GLOB_ROM_CFG: usize = 0x4000_1044;
    const DATA_BASE: u32 = 0x0007_0000;
    const DATA_FRAME: u32 = 0x0008_0000;

    #[inline(always)]
    unsafe fn w8(addr: usize, v: u8) {
        unsafe { core::ptr::write_volatile(addr as *mut u8, v) };
    }

    #[inline(always)]
    unsafe fn r8(addr: usize) -> u8 {
        unsafe { core::ptr::read_volatile(addr as *const u8) }
    }

    #[inline(always)]
    unsafe fn wait_busy() -> bool {
        for _ in 0..0x80000u32 {
            if unsafe { r8(FLASH_CTRL) } & 0x80 == 0 {
                return true;
            }
        }
        false
    }

    #[inline(always)]
    unsafe fn begin(cmd: u8) {
        unsafe {
            w8(FLASH_CTRL, 0x00);
            w8(FLASH_CTRL, 0x05);
            core::arch::asm!("nop", "nop", options(nomem, nostack));
            w8(FLASH_DATA, cmd);
        }
    }

    #[inline(always)]
    unsafe fn unlock_rom(enable: bool) {
        unsafe {
            core::arch::asm!("fence.i", options(nomem, nostack));
            w8(SAFE_ACCESS_SIG, 0x57);
            w8(SAFE_ACCESS_SIG, 0xA8);
            core::arch::asm!("fence.i", options(nomem, nostack));
            let mut cfg = r8(GLOB_ROM_CFG);
            if enable {
                cfg |= 1 << 4; // ROM_DATA_WE
            } else {
                cfg &= !(1 << 4);
            }
            w8(GLOB_ROM_CFG, cfg);
            w8(SAFE_ACCESS_SIG, 0x00);
            core::arch::asm!("fence.i", options(nomem, nostack));
        }
    }

    #[inline(always)]
    unsafe fn send_addr(offset: u32) -> bool {
        let addr = (DATA_BASE + offset) | DATA_FRAME;
        unsafe {
            if !wait_busy() {
                return false;
            }
            w8(FLASH_DATA, (addr >> 16) as u8);
            if !wait_busy() {
                return false;
            }
            w8(FLASH_DATA, (addr >> 8) as u8);
            if !wait_busy() {
                return false;
            }
            w8(FLASH_DATA, addr as u8);
            wait_busy()
        }
    }

    #[inline(always)]
    unsafe fn poll_status() -> bool {
        for _ in 0..0x80000u32 {
            unsafe {
                begin(0x05);
                if !wait_busy() {
                    return false;
                }
                w8(FLASH_DATA, 0xFF);
                if !wait_busy() {
                    return false;
                }
                let st = r8(FLASH_DATA);
                w8(FLASH_CTRL, 0x00);
                if st & 0x01 == 0 {
                    return true;
                }
            }
        }
        false
    }

    #[unsafe(link_section = ".highcode")]
    #[inline(never)]
    pub unsafe fn read(offset: u32, dst: *mut u8, len: usize) -> bool {
        critical_section::with(|_| unsafe {
            begin(0x0B);
            if !send_addr(offset) {
                w8(FLASH_CTRL, 0x00);
                return false;
            }
            w8(FLASH_DATA, 0x00); // dummy byte
            if !wait_busy() {
                w8(FLASH_CTRL, 0x00);
                return false;
            }
            for i in 0..len {
                w8(FLASH_DATA, 0xFF);
                if !wait_busy() {
                    w8(FLASH_CTRL, 0x00);
                    return false;
                }
                *dst.add(i) = r8(FLASH_DATA);
            }
            w8(FLASH_CTRL, 0x00);
            true
        })
    }

    #[unsafe(link_section = ".highcode")]
    #[inline(never)]
    pub unsafe fn erase_page(offset: u32) -> bool {
        critical_section::with(|_| unsafe {
            unlock_rom(true);
            begin(0x06);
            let ok = wait_busy() && {
                begin(0x81);
                send_addr(offset)
            };
            w8(FLASH_CTRL, 0x00);
            let done = ok && poll_status();
            unlock_rom(false);
            done
        })
    }

    #[unsafe(link_section = ".highcode")]
    #[inline(never)]
    pub unsafe fn write_ram(offset: u32, src: *const u8, len: usize) -> bool {
        critical_section::with(|_| unsafe {
            unlock_rom(true);
            let mut ok = true;
            for i in 0..len {
                begin(0x06);
                if !wait_busy() {
                    ok = false;
                    break;
                }
                begin(0x02);
                if !send_addr(offset + i as u32) {
                    ok = false;
                    break;
                }
                w8(FLASH_DATA, *src.add(i));
                if !wait_busy() {
                    ok = false;
                    break;
                }
                w8(FLASH_CTRL, 0x00);
                if !poll_status() {
                    ok = false;
                    break;
                }
            }
            w8(FLASH_CTRL, 0x00);
            unlock_rom(false);
            ok
        })
    }
}

pub struct Ch592DataFlash;

impl Ch592DataFlash {
    pub const fn new() -> Self {
        Self
    }

    const CAPACITY: usize = 32 * 1024;
    const HW_PAGE: u32 = 256;
    const LOGICAL_SECTOR: usize = 1024;
}

impl FlashErrorType for Ch592DataFlash {
    type Error = DataFlashError;
}

impl ReadNorFlash for Ch592DataFlash {
    const READ_SIZE: usize = 1;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        if offset as usize + bytes.len() > Self::CAPACITY {
            return Err(DataFlashError::OutOfBounds);
        }
        if unsafe { isp592::read(offset, bytes.as_mut_ptr(), bytes.len()) } {
            Ok(())
        } else {
            Err(DataFlashError::Timeout)
        }
    }

    fn capacity(&self) -> usize {
        Self::CAPACITY
    }
}

impl NorFlash for Ch592DataFlash {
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
            if !unsafe { isp592::erase_page(page) } {
                return Err(DataFlashError::Timeout);
            }
            page += Self::HW_PAGE;
        }
        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if offset as usize + bytes.len() > Self::CAPACITY {
            return Err(DataFlashError::OutOfBounds);
        }
        if (bytes.as_ptr() as usize) >= 0x2000_0000 {
            return if unsafe { isp592::write_ram(offset, bytes.as_ptr(), bytes.len()) } {
                Ok(())
            } else {
                Err(DataFlashError::Timeout)
            };
        }
        let mut off = offset;
        for chunk in bytes.chunks(32) {
            let mut ram = [0u8; 32];
            ram[..chunk.len()].copy_from_slice(chunk);
            if !unsafe { isp592::write_ram(off, ram.as_ptr(), chunk.len()) } {
                return Err(DataFlashError::Timeout);
            }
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
        w.set_pga_gain10(3);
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
