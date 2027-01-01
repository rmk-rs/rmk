//! Cooperative polled WCH CH592 USBFS `embassy-usb-driver 0.3` implementation.
//!
//! Mirrors `ch32-rs/ch5xx-hal#28` (`Driver::new_polled`, caller-supplied 4-byte
//! aligned SRAM arena, 8 endpoints EP0–EP7 with bidirectional split
//! `[RX 64 B | TX <=64 B]`, hardware `AUTO_TOG` on non-EP4 endpoints, explicit
//! `Ep0State` machine with `ep0_generation` + `UIS_SETUP_ACT` protection, and
//! fast zero-CS idle `poll_hardware()`) ported to `embassy-usb-driver 0.3`.
//!
//! Once `embassy-usb-driver 0.3` is published on crates.io and `ch5xx-hal#28`
//! merges and bumps to `0.3`, this file can be replaced by
//! `ch5xx_hal::usb::Driver::new_polled`.

use core::cell::UnsafeCell;
use core::future::poll_fn;
use core::marker::PhantomData;
use core::sync::atomic::{Ordering, compiler_fence};
use core::task::Poll;

use ch5xx_metapac as pac;
use embassy_usb_driver as driver;
use embassy_usb_driver::{
    Direction, EndpointAddress, EndpointAllocError, EndpointConfig, EndpointDisabledError, EndpointError, EndpointInfo,
    EndpointType, Event, Speed, Unsupported,
};

const EP_COUNT: usize = 8;
const MAX_PACKET: usize = 64;
const SRAM_BASE: usize = 0x2000_0000;
const DMA_WINDOW: usize = 64 * 1024;
const ALLOC_ORDER: &[usize] = &[1, 2, 3, 5, 6, 7, 4];

const EVT_RESET: u8 = 1 << 0;
const EVT_SUSPEND: u8 = 1 << 1;
const EVT_RESUME: u8 = 1 << 2;

#[inline]
const fn align4(len: usize) -> usize {
    (len + 3) & !3
}

/// Minimum bytes required in `endpoint_memory` for a USBFS device.
pub const fn buffer_size(in_max_packet_sizes: &[u16], out_endpoint_count: usize) -> usize {
    let mut total = 3 + MAX_PACKET;
    let mut i = 0;
    while i < in_max_packet_sizes.len() {
        total += align4(in_max_packet_sizes[i] as usize);
        i += 1;
    }
    total + out_endpoint_count * MAX_PACKET
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Token {
    Out = 0,
    Sof = 1,
    In = 2,
    Idle = 3,
}

impl Token {
    fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            1 => Token::Sof,
            2 => Token::In,
            3 => Token::Idle,
            _ => Token::Out,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Response {
    Ack = 0b00,
    Nak = 0b10,
    Stall = 0b11,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ep0State {
    Idle,
    Setup,
    DataOut,
    Stalled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferStep {
    Transfer,
    Acknowledge,
    Setup,
}

#[derive(Clone, Copy, Default)]
struct EndpointSpec {
    has_in: bool,
    has_out: bool,
    in_mps: u16,
}

impl EndpointSpec {
    fn bytes(self) -> usize {
        match (self.has_out, self.has_in) {
            (false, false) => 0,
            (true, false) => MAX_PACKET,
            (false, true) => align4(usize::from(self.in_mps)),
            (true, true) => MAX_PACKET + align4(usize::from(self.in_mps)),
        }
    }
}

#[derive(Clone, Copy)]
struct Arena {
    base: usize,
    capacity: usize,
}

impl Arena {
    fn new(endpoint_memory: &mut [u8]) -> Self {
        let address = endpoint_memory.as_mut_ptr() as usize;
        let len = endpoint_memory.len();
        assert!(
            address >= SRAM_BASE && address.checked_add(len).is_some_and(|e| e <= SRAM_BASE + DMA_WINDOW),
            "USB endpoint_memory must lie inside CH592 DMA SRAM window"
        );
        let aligned = (address + 3) & !3;
        let capacity = len
            .checked_sub(aligned - address)
            .expect("USB endpoint_memory too small");
        assert!(capacity >= MAX_PACKET, "USB endpoint_memory smaller than 64 B");
        Self {
            base: aligned,
            capacity,
        }
    }
}

#[inline]
fn mask_has(mask: u8, index: usize) -> bool {
    (mask & (1u8 << index)) != 0
}

#[inline]
fn mask_set(mask: &mut u8, index: usize, value: bool) {
    let bit = 1u8 << index;
    if value {
        *mask |= bit;
    } else {
        *mask &= !bit;
    }
}

#[inline]
fn dma_address(address: usize) -> u16 {
    debug_assert!(address & 3 == 0);
    (address & 0xFFFF) as u16
}

#[inline]
unsafe fn read_volatile_bytes(address: usize, out: &mut [u8]) {
    let src = address as *const u8;
    for (slot, byte) in out.iter_mut().enumerate() {
        *byte = unsafe { core::ptr::read_volatile(src.add(slot)) };
    }
}

#[inline]
unsafe fn write_volatile_bytes(address: usize, input: &[u8]) {
    let dst = address as *mut u8;
    for (slot, byte) in input.iter().enumerate() {
        unsafe { core::ptr::write_volatile(dst.add(slot), *byte) };
    }
}

macro_rules! modify_ctrl {
    ($regs:expr, $index:expr, |$w:ident| $body:expr) => {
        match $index {
            0 => $regs.uep0_ctrl().modify(|$w| $body),
            1 => $regs.uep1_ctrl().modify(|$w| $body),
            2 => $regs.uep2_ctrl().modify(|$w| $body),
            3 => $regs.uep3_ctrl().modify(|$w| $body),
            4 => $regs.uep4_ctrl().modify(|$w| $body),
            5 => $regs.uep5_ctrl().modify(|$w| $body),
            6 => $regs.uep6_ctrl().modify(|$w| $body),
            _ => $regs.uep7_ctrl().modify(|$w| $body),
        }
    };
}

macro_rules! read_ctrl {
    ($regs:expr, $index:expr, |$w:ident| $body:expr) => {
        match $index {
            0 => {
                let $w = $regs.uep0_ctrl().read();
                $body
            }
            1 => {
                let $w = $regs.uep1_ctrl().read();
                $body
            }
            2 => {
                let $w = $regs.uep2_ctrl().read();
                $body
            }
            3 => {
                let $w = $regs.uep3_ctrl().read();
                $body
            }
            4 => {
                let $w = $regs.uep4_ctrl().read();
                $body
            }
            5 => {
                let $w = $regs.uep5_ctrl().read();
                $body
            }
            6 => {
                let $w = $regs.uep6_ctrl().read();
                $body
            }
            _ => {
                let $w = $regs.uep7_ctrl().read();
                $body
            }
        }
    };
}

#[inline]
fn hardware_setup_pending() -> bool {
    let regs = pac::USB;
    regs.int_fg().read().uif_transfer() && regs.int_st().read().uis_setup_act()
}

#[inline(never)]
fn set_response(index: usize, direction: Direction, response: Response) {
    let regs = pac::USB;
    modify_ctrl!(regs, index, |w| match direction {
        Direction::In => w.set_mask_uep_t_res(response as u8),
        Direction::Out => w.set_mask_uep_r_res(response as u8),
    });
}

#[inline(never)]
fn endpoint_response(index: usize, direction: Direction) -> Response {
    let regs = pac::USB;
    let bits = read_ctrl!(regs, index, |w| match direction {
        Direction::In => w.mask_uep_t_res(),
        Direction::Out => w.mask_uep_r_res(),
    });
    match bits {
        0b00 => Response::Ack,
        0b11 => Response::Stall,
        _ => Response::Nak,
    }
}

#[inline(never)]
fn set_toggle(index: usize, direction: Direction, data1: bool) {
    let regs = pac::USB;
    modify_ctrl!(regs, index, |w| match direction {
        Direction::In => w.set_uep_t_tog(data1),
        Direction::Out => w.set_uep_r_tog(data1),
    });
}

#[inline(never)]
fn flip_toggle(index: usize, direction: Direction) {
    let regs = pac::USB;
    modify_ctrl!(regs, index, |w| match direction {
        Direction::In => w.set_uep_t_tog(!w.uep_t_tog()),
        Direction::Out => w.set_uep_r_tog(!w.uep_r_tog()),
    });
}

#[inline(never)]
fn nak_and_flip_toggle(index: usize, direction: Direction) {
    let regs = pac::USB;
    modify_ctrl!(regs, index, |w| match direction {
        Direction::In => {
            w.set_mask_uep_t_res(Response::Nak as u8);
            w.set_uep_t_tog(!w.uep_t_tog());
        }
        Direction::Out => {
            w.set_mask_uep_r_res(Response::Nak as u8);
            w.set_uep_r_tog(!w.uep_r_tog());
        }
    });
}

#[inline(never)]
fn set_tx_len(index: usize, len: u8) {
    let regs = pac::USB;
    match index {
        0 => regs.uep0_t_len().write(|w| w.set_uep0_t_len(len)),
        1 => regs.uep1_t_len().write(|w| w.set_uep1_t_len(len)),
        2 => regs.uep2_t_len().write(|w| w.set_uep2_t_len(len)),
        3 => regs.uep3_t_len().write(|w| w.set_uep3_t_len(len)),
        4 => regs.uep4_t_len().write(|w| w.set_uep4_t_len(len)),
        5 => regs.uep5_t_len().write(|w| w.set_uep5_t_len(len)),
        6 => regs.uep6_t_len().write(|w| w.set_uep6_t_len(len)),
        _ => regs.uep7_t_len().write(|w| w.set_uep7_t_len(len)),
    }
}

#[inline(never)]
fn program_endpoint_mod_and_dma(inner: &Inner, index: usize) {
    let regs = pac::USB;
    let rx = mask_has(inner.alloc_out, index);
    let tx = mask_has(inner.alloc_in, index);
    let base = inner.ep_dma_base[index];

    match index {
        1 => {
            if rx || tx {
                regs.uep1_dma().write(|w| w.set_uep1_dma(dma_address(base)));
            }
            regs.uep4_1_mod().modify(|w| {
                w.set_uep1_buf_mod(false);
                w.set_uep1_rx_en(rx);
                w.set_uep1_tx_en(tx);
            });
        }
        2 => {
            if rx || tx {
                regs.uep2_dma().write(|w| w.set_uep2_dma(dma_address(base)));
            }
            regs.uep2_3_mod().modify(|w| {
                w.set_uep2_buf_mod(false);
                w.set_uep2_rx_en(rx);
                w.set_uep2_tx_en(tx);
            });
        }
        3 => {
            if rx || tx {
                regs.uep3_dma().write(|w| w.set_uep3_dma(dma_address(base)));
            }
            regs.uep2_3_mod().modify(|w| {
                w.set_uep3_buf_mod(false);
                w.set_uep3_rx_en(rx);
                w.set_uep3_tx_en(tx);
            });
        }
        4 => {
            regs.uep4_1_mod().modify(|w| {
                w.set_uep4_rx_en(rx);
                w.set_uep4_tx_en(tx);
            });
        }
        5 => {
            if rx || tx {
                regs.uep5_dma().write(|w| w.set_uep5_dma(dma_address(base)));
            }
            regs.uep567_mod().modify(|w| {
                w.set_uep5_rx_en(rx);
                w.set_uep5_tx_en(tx);
            });
        }
        6 => {
            if rx || tx {
                regs.uep6_dma().write(|w| w.set_uep6_dma(dma_address(base)));
            }
            regs.uep567_mod().modify(|w| {
                w.set_uep6_rx_en(rx);
                w.set_uep6_tx_en(tx);
            });
        }
        _ => {
            if rx || tx {
                regs.uep7_dma().write(|w| w.set_uep7_dma(dma_address(base)));
            }
            regs.uep567_mod().modify(|w| {
                w.set_uep7_rx_en(rx);
                w.set_uep7_tx_en(tx);
            });
        }
    }

    if rx || tx {
        // Keep hardware AUTO_TOG disabled on all endpoints (matching ch5xx-hal#28)
        // so the SIE never mutates UEPn_CTRL concurrently with CPU register updates.
        modify_ctrl!(regs, index, |w| w.set_uep_auto_tog(false));
    }
}

struct Inner {
    powered: bool,
    alloc_in: u8,
    alloc_out: u8,
    enabled_in: u8,
    enabled_out: u8,
    stalled_in: u8,
    stalled_out: u8,
    in_done: u8,
    tx_busy: u8,
    out_done: u8,
    rx_busy: u8,
    events: u8,
    ep0_state: Ep0State,
    ep0_setup: bool,
    out_len: [u8; EP_COUNT],
    ep_dma_base: [usize; EP_COUNT],
    ep0_setup_packet: [u8; 8],
    ep0_generation: u32,
    in_generation: [u8; EP_COUNT],
    out_generation: [u8; EP_COUNT],
}

impl Inner {
    const fn new() -> Self {
        Self {
            powered: false,
            alloc_in: 0,
            alloc_out: 0,
            enabled_in: 0,
            enabled_out: 0,
            stalled_in: 0,
            stalled_out: 0,
            in_done: 0,
            tx_busy: 0,
            out_done: 0,
            rx_busy: 0,
            events: 0,
            ep0_state: Ep0State::Idle,
            ep0_setup: false,
            out_len: [0; EP_COUNT],
            ep_dma_base: [0; EP_COUNT],
            ep0_setup_packet: [0; 8],
            ep0_generation: 0,
            in_generation: [0; EP_COUNT],
            out_generation: [0; EP_COUNT],
        }
    }

    #[inline]
    fn ep0_current(&self, generation: u32) -> bool {
        self.powered && !self.ep0_setup && self.ep0_generation == generation
    }

    #[inline]
    fn ep_buffer_addr(&self, index: usize, direction: Direction) -> usize {
        let base = self.ep_dma_base[index];
        if index != 0 && direction == Direction::In && mask_has(self.alloc_out, index) {
            base + MAX_PACKET
        } else {
            base
        }
    }
}

struct State(UnsafeCell<Inner>);

unsafe impl Sync for State {}

static STATE: State = State(UnsafeCell::new(Inner::new()));

#[inline(never)]
fn cs_enter() -> critical_section::RestoreState {
    unsafe { critical_section::acquire() }
}

#[inline(never)]
fn cs_exit(token: critical_section::RestoreState) {
    unsafe { critical_section::release(token) }
}

struct CsGuard(critical_section::RestoreState);

impl Drop for CsGuard {
    #[inline]
    fn drop(&mut self) {
        cs_exit(self.0);
    }
}

#[inline]
fn with_state<R>(f: impl FnOnce(&mut Inner) -> R) -> R {
    let _guard = CsGuard(cs_enter());
    let inner = unsafe { &mut *STATE.0.get() };
    f(inner)
}

#[inline(never)]
fn service_interrupt(inner: &mut Inner) {
    if !inner.powered {
        return;
    }
    let regs = pac::USB;
    let flags = regs.int_fg().read();

    if flags.uif_bus_rst__uif_detect() {
        regs.dev_ad().write(|w| w.set_mask_usb_addr(0));
        inner.ep0_generation = inner.ep0_generation.wrapping_add(1);
        for index in 1..EP_COUNT {
            inner.in_generation[index] = inner.in_generation[index].wrapping_add(1);
            inner.out_generation[index] = inner.out_generation[index].wrapping_add(1);
        }
        inner.ep0_setup = false;
        inner.ep0_state = Ep0State::Idle;
        inner.enabled_in = 0;
        inner.enabled_out = 0;
        inner.stalled_in = 0;
        inner.stalled_out = 0;
        inner.in_done = 0;
        inner.tx_busy = 0;
        inner.out_done = 0;
        inner.rx_busy = 0;

        for index in 1..EP_COUNT {
            set_response(index, Direction::In, Response::Nak);
            set_response(index, Direction::Out, Response::Nak);
        }
        set_response(0, Direction::Out, Response::Ack);
        set_response(0, Direction::In, Response::Nak);
        set_toggle(0, Direction::In, false);
        set_toggle(0, Direction::Out, false);
        inner.events |= EVT_RESET;
        regs.int_fg().write(|w| {
            w.set_uif_bus_rst__uif_detect(true);
            w.set_uif_transfer(flags.uif_transfer());
        });
    }

    if flags.uif_suspend() {
        inner.events |= if regs.mis_st().read().ums_suspend() {
            EVT_SUSPEND
        } else {
            EVT_RESUME
        };
        regs.int_fg().write(|w| w.set_uif_suspend(true));
    }

    if flags.uif_fifo_ov() {
        regs.int_fg().write(|w| w.set_uif_fifo_ov(true));
    }

    if flags.uif_transfer() && !flags.uif_bus_rst__uif_detect() {
        let status = regs.int_st().read();
        let endpoint = status.mask_uis_h_res__mask_uis_endp() as usize;
        let token = Token::from_bits(status.mask_uis_token());
        let setup = status.uis_setup_act();
        let accepted = flags.u_tog_ok();

        let captured_setup = if setup {
            let mut raw = [0u8; 8];
            unsafe { read_volatile_bytes(inner.ep_dma_base[0], &mut raw) };
            Some(raw)
        } else {
            None
        };

        let steps = [
            Some(TransferStep::Transfer),
            if setup && token != Token::Idle {
                Some(TransferStep::Acknowledge)
            } else {
                None
            },
            if setup { Some(TransferStep::Setup) } else { None },
            Some(TransferStep::Acknowledge),
        ];

        for step in steps.into_iter().flatten() {
            match step {
                TransferStep::Transfer if endpoint < EP_COUNT => match token {
                    Token::In => {
                        if endpoint == 0 {
                            if mask_has(inner.tx_busy, 0) {
                                set_response(0, Direction::In, Response::Nak);
                                mask_set(&mut inner.tx_busy, 0, false);
                                mask_set(&mut inner.in_done, 0, true);
                            }
                        } else if mask_has(inner.enabled_in, endpoint)
                            && !mask_has(inner.stalled_in, endpoint)
                            && mask_has(inner.tx_busy, endpoint)
                        {
                            nak_and_flip_toggle(endpoint, Direction::In);
                            mask_set(&mut inner.tx_busy, endpoint, false);
                            mask_set(&mut inner.in_done, endpoint, true);
                        } else {
                            let response = if mask_has(inner.stalled_in, endpoint) {
                                Response::Stall
                            } else {
                                Response::Nak
                            };
                            set_response(endpoint, Direction::In, response);
                        }
                    }
                    Token::Out => {
                        if endpoint == 0 {
                            if inner.ep0_state == Ep0State::DataOut {
                                if accepted {
                                    inner.out_len[0] = regs.rx_len().read().rx_len();
                                    set_response(0, Direction::Out, Response::Nak);
                                    inner.ep0_state = Ep0State::Setup;
                                    mask_set(&mut inner.out_done, 0, true);
                                } else {
                                    set_response(0, Direction::Out, Response::Ack);
                                }
                            }
                        } else if !mask_has(inner.enabled_out, endpoint)
                            || mask_has(inner.stalled_out, endpoint)
                            || !mask_has(inner.rx_busy, endpoint)
                        {
                            let response = if mask_has(inner.stalled_out, endpoint) {
                                Response::Stall
                            } else {
                                Response::Nak
                            };
                            set_response(endpoint, Direction::Out, response);
                        } else if accepted {
                            inner.out_len[endpoint] = regs.rx_len().read().rx_len();
                            nak_and_flip_toggle(endpoint, Direction::Out);
                            mask_set(&mut inner.rx_busy, endpoint, false);
                            mask_set(&mut inner.out_done, endpoint, true);
                        } else {
                            set_response(endpoint, Direction::Out, Response::Ack);
                        }
                    }
                    Token::Idle | Token::Sof => {}
                },
                TransferStep::Transfer => {}
                TransferStep::Acknowledge => {
                    regs.int_fg().write(|w| w.set_uif_transfer(true));
                }
                TransferStep::Setup => {
                    if let Some(raw) = captured_setup {
                        inner.ep0_setup_packet = raw;
                    }
                    inner.ep0_generation = inner.ep0_generation.wrapping_add(1);
                    for generation in &mut inner.in_generation {
                        *generation = generation.wrapping_add(1);
                    }
                    mask_set(&mut inner.in_done, 0, false);
                    mask_set(&mut inner.tx_busy, 0, false);
                    mask_set(&mut inner.out_done, 0, false);
                    inner.ep0_state = Ep0State::Setup;
                    inner.ep0_setup = true;
                    set_toggle(0, Direction::In, true);
                    set_toggle(0, Direction::Out, true);
                    set_response(0, Direction::In, Response::Nak);
                    set_response(0, Direction::Out, Response::Nak);
                }
            }
        }
    }
}

/// Service pending USB hardware flags without enabling the USB NVIC IRQ.
pub fn poll_hardware() {
    let flags = pac::USB.int_fg().read();
    if !flags.uif_bus_rst__uif_detect() && !flags.uif_suspend() && !flags.uif_fifo_ov() && !flags.uif_transfer() {
        return;
    }
    with_state(service_interrupt);
}

fn enable_usb_clock() {
    unsafe {
        crate::board::with_safe_access(|| {
            pac::SYS.slp_clk_off1().modify(|w| w.set_slp_clk_usb(false));
        });
    }
}

fn set_usb_pins(enabled: bool) {
    critical_section::with(|_| {
        pac::SYS.pin_analog_ie().modify(|w| {
            w.set_pin_usb_ie(enabled);
            w.set_pin_usb_dp_pu(enabled);
        });
    });
}

pub struct WchUsbDriver<'d> {
    arena: Arena,
    specs: [EndpointSpec; EP_COUNT],
    in_types: [Option<EndpointType>; EP_COUNT],
    out_types: [Option<EndpointType>; EP_COUNT],
    _memory: PhantomData<&'d mut [u8]>,
}

#[inline(never)]
fn quiesce_hardware() {
    let regs = pac::USB;
    regs.int_en().write(|_| {});
    regs.ctrl().write(|w| {
        w.set_uc_reset_sie(true);
        w.set_uc_clr_all(true);
    });
    regs.ctrl().write(|_| {});
    set_usb_pins(false);

    with_state(|inner| {
        inner.powered = false;
        inner.ep0_generation = inner.ep0_generation.wrapping_add(1);
        for index in 1..EP_COUNT {
            inner.in_generation[index] = inner.in_generation[index].wrapping_add(1);
            inner.out_generation[index] = inner.out_generation[index].wrapping_add(1);
        }
        inner.ep0_setup = false;
        inner.ep0_state = Ep0State::Idle;
        inner.enabled_in = 0;
        inner.enabled_out = 0;
        inner.stalled_in = 0;
        inner.stalled_out = 0;
        inner.in_done = 0;
        inner.tx_busy = 0;
        inner.out_done = 0;
        inner.rx_busy = 0;
    });
}

impl WchUsbDriver<'static> {
    /// Create a cooperative polled USBFS driver backed by a `'static` DMA arena.
    ///
    /// Requiring `&'static mut [u8]` ensures the DMA storage remains valid even
    /// if the bus is leaked with `core::mem::forget` without disabling USB.
    pub fn new_polled(endpoint_memory: &'static mut [u8]) -> Self {
        let arena = Arena::new(endpoint_memory);
        if with_state(|inner| inner.powered) {
            quiesce_hardware();
        }
        Self {
            arena,
            specs: [EndpointSpec::default(); EP_COUNT],
            in_types: [None; EP_COUNT],
            out_types: [None; EP_COUNT],
            _memory: PhantomData,
        }
    }
}

impl<'d> WchUsbDriver<'d> {
    fn pick_index(
        &self,
        direction: Direction,
        ep_type: EndpointType,
        requested: Option<EndpointAddress>,
    ) -> Option<usize> {
        let is_free = |index: usize| match direction {
            Direction::In => !self.specs[index].has_in,
            Direction::Out => !self.specs[index].has_out,
        };
        if let Some(address) = requested {
            if address.direction() != direction {
                return None;
            }
            let index = address.index();
            return (index != 0 && index < EP_COUNT && is_free(index)).then_some(index);
        }

        let mut best: Option<(u8, usize)> = None;
        for &index in ALLOC_ORDER {
            if !is_free(index) {
                continue;
            }
            let other_type = match direction {
                Direction::In => self.out_types[index],
                Direction::Out => self.in_types[index],
            };
            let rank = if index == 4 {
                3
            } else if !self.specs[index].has_in && !self.specs[index].has_out {
                0
            } else if other_type == Some(ep_type) {
                1
            } else {
                2
            };
            if best.is_none_or(|(best_rank, _)| rank < best_rank) {
                best = Some((rank, index));
                if rank == 0 {
                    break;
                }
            }
        }
        best.map(|(_, index)| index)
    }

    #[inline(never)]
    fn alloc(&mut self, direction: Direction, config: &EndpointConfig) -> Result<usize, EndpointAllocError> {
        if config.ep_type == EndpointType::Control
            || config.max_packet_size == 0
            || usize::from(config.max_packet_size) > MAX_PACKET
        {
            return Err(EndpointAllocError);
        }
        let index = self
            .pick_index(direction, config.ep_type, config.addr)
            .ok_or(EndpointAllocError)?;
        let prev = self.specs[index];
        match direction {
            Direction::In => {
                self.specs[index].has_in = true;
                self.specs[index].in_mps = config.max_packet_size;
            }
            Direction::Out => {
                self.specs[index].has_out = true;
            }
        }
        let mut required = MAX_PACKET;
        for spec in &self.specs[1..] {
            required += spec.bytes();
        }
        if required > self.arena.capacity {
            self.specs[index] = prev;
            return Err(EndpointAllocError);
        }
        match direction {
            Direction::In => self.in_types[index] = Some(config.ep_type),
            Direction::Out => self.out_types[index] = Some(config.ep_type),
        }
        Ok(index)
    }
}

impl<'d> driver::Driver<'d> for WchUsbDriver<'d> {
    type EndpointOut = WchEndpoint<'d, Out>;
    type EndpointIn = WchEndpoint<'d, In>;
    type Bus = WchUsbBus<'d>;

    fn max_speed(&self) -> Speed {
        Speed::Full
    }

    fn alloc_endpoint_out(&mut self, config: &EndpointConfig) -> Result<Self::EndpointOut, EndpointAllocError> {
        let index = self.alloc(Direction::Out, config)?;
        Ok(WchEndpoint::new(EndpointInfo::new(
            EndpointAddress::from_parts(index, Direction::Out),
            config.ep_type,
            config.max_packet_size,
            config.interval,
        )))
    }

    fn alloc_endpoint_in(&mut self, config: &EndpointConfig) -> Result<Self::EndpointIn, EndpointAllocError> {
        let index = self.alloc(Direction::In, config)?;
        Ok(WchEndpoint::new(EndpointInfo::new(
            EndpointAddress::from_parts(index, Direction::In),
            config.ep_type,
            config.max_packet_size,
            config.interval,
        )))
    }

    fn start(self, control_max_packet_size: u16) -> Self::Bus {
        assert!(
            control_max_packet_size != 0 && usize::from(control_max_packet_size) <= MAX_PACKET,
            "USB control packet size must be 1..=64 bytes"
        );
        let mut ep_dma_base = [0usize; EP_COUNT];
        ep_dma_base[0] = self.arena.base;
        let mut cursor = MAX_PACKET;
        // Hardware places EP4 directly after EP0 (`UEP0_DMA + 64`).
        let ep4_size = self.specs[4].bytes();
        if ep4_size != 0 {
            ep_dma_base[4] = self.arena.base + cursor;
            cursor += ep4_size;
        }
        for index in 1..EP_COUNT {
            if index != 4 {
                let size = self.specs[index].bytes();
                if size != 0 {
                    ep_dma_base[index] = self.arena.base + cursor;
                    cursor += size;
                }
            }
        }
        assert!(cursor <= self.arena.capacity);

        let generation = with_state(|inner| {
            let mut alloc_in = 0u8;
            let mut alloc_out = 0u8;
            for (index, spec) in self.specs.iter().enumerate() {
                if spec.has_in {
                    alloc_in |= 1u8 << index;
                }
                if spec.has_out {
                    alloc_out |= 1u8 << index;
                }
            }
            let generation = inner.ep0_generation.wrapping_add(1);
            *inner = Inner {
                alloc_in,
                alloc_out,
                ep_dma_base,
                ep0_generation: generation,
                ..Inner::new()
            };
            generation
        });

        enable_usb_clock();
        let regs = pac::USB;
        regs.int_en().write(|_| {});
        regs.ctrl().write(|w| {
            w.set_uc_reset_sie(true);
            w.set_uc_clr_all(true);
        });
        regs.ctrl().write(|w| w.set_uc_reset_sie(false));
        regs.dev_ad().write(|w| w.set_mask_usb_addr(0));
        regs.int_fg().write(|w| {
            w.set_uif_bus_rst__uif_detect(true);
            w.set_uif_transfer(true);
            w.set_uif_suspend(true);
            w.set_uif_fifo_ov(true);
        });

        regs.uep0_dma().write(|w| w.set_uep0_dma(dma_address(ep_dma_base[0])));
        regs.uep0_t_len().write(|w| w.set_uep0_t_len(0));
        set_response(0, Direction::Out, Response::Ack);
        set_response(0, Direction::In, Response::Nak);

        WchUsbBus {
            max_packet_size: usize::from(control_max_packet_size),
            inited: false,
            control_gen: generation,
            _memory: PhantomData,
        }
    }
}

pub struct WchUsbBus<'d> {
    max_packet_size: usize,
    inited: bool,
    control_gen: u32,
    _memory: PhantomData<&'d mut [u8]>,
}

impl WchUsbBus<'_> {
    async fn wait_ep0(&self, direction: Direction) -> Result<(), EndpointDisabledError> {
        let generation = self.control_gen;
        poll_fn(|_| {
            with_state(|inner| {
                service_interrupt(inner);
                if !inner.ep0_current(generation) {
                    return Poll::Ready(Err(EndpointDisabledError));
                }
                let mask = match direction {
                    Direction::In => &mut inner.in_done,
                    Direction::Out => &mut inner.out_done,
                };
                if mask_has(*mask, 0) {
                    mask_set(mask, 0, false);
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
        })
        .await
    }

    async fn send_ep0_in_packet(&self, chunk: &[u8]) -> Result<(), EndpointDisabledError> {
        let generation = self.control_gen;
        with_state(|inner| {
            service_interrupt(inner);
            if !inner.ep0_current(generation) || hardware_setup_pending() {
                return Err(EndpointDisabledError);
            }
            if !chunk.is_empty() {
                unsafe { write_volatile_bytes(inner.ep_dma_base[0], chunk) };
                compiler_fence(Ordering::SeqCst);
                if hardware_setup_pending() {
                    return Err(EndpointDisabledError);
                }
            }
            mask_set(&mut inner.in_done, 0, false);
            mask_set(&mut inner.tx_busy, 0, true);
            set_tx_len(0, chunk.len() as u8);
            set_response(0, Direction::In, Response::Ack);
            Ok(())
        })?;
        self.wait_ep0(Direction::In).await?;
        with_state(|inner| {
            service_interrupt(inner);
            if !inner.ep0_current(generation) {
                return Err(EndpointDisabledError);
            }
            flip_toggle(0, Direction::In);
            Ok(())
        })
    }

    fn enter_idle_if_current(&self) {
        let generation = self.control_gen;
        with_state(|inner| {
            service_interrupt(inner);
            if inner.ep0_current(generation) && !hardware_setup_pending() {
                inner.ep0_state = Ep0State::Idle;
                set_response(0, Direction::Out, Response::Ack);
            }
        });
    }

    async fn accept_status(&self) -> Result<(), EndpointDisabledError> {
        let generation = self.control_gen;
        with_state(|inner| {
            service_interrupt(inner);
            if !inner.ep0_current(generation) || hardware_setup_pending() {
                return Err(EndpointDisabledError);
            }
            mask_set(&mut inner.in_done, 0, false);
            mask_set(&mut inner.tx_busy, 0, true);
            set_tx_len(0, 0);
            set_toggle(0, Direction::In, true);
            set_response(0, Direction::In, Response::Ack);
            Ok(())
        })?;
        self.wait_ep0(Direction::In).await
    }
}

impl driver::Bus for WchUsbBus<'_> {
    async fn enable(&mut self) {
        let regs = pac::USB;
        with_state(|inner| {
            regs.dev_ad().write(|w| w.set_mask_usb_addr(0));
            regs.uep0_dma()
                .write(|w| w.set_uep0_dma(dma_address(inner.ep_dma_base[0])));
            inner.ep0_setup = false;
            inner.ep0_state = Ep0State::Idle;
            inner.enabled_in = 0;
            inner.enabled_out = 0;
            inner.stalled_in = 0;
            inner.stalled_out = 0;
            inner.in_done = 0;
            inner.tx_busy = 0;
            inner.out_done = 0;
            inner.rx_busy = 0;
            set_tx_len(0, 0);
            set_toggle(0, Direction::In, false);
            set_toggle(0, Direction::Out, false);
            set_response(0, Direction::Out, Response::Ack);
            set_response(0, Direction::In, Response::Nak);

            for index in 1..EP_COUNT {
                program_endpoint_mod_and_dma(inner, index);
                set_toggle(index, Direction::In, false);
                set_toggle(index, Direction::Out, false);
                set_response(index, Direction::In, Response::Nak);
                set_response(index, Direction::Out, Response::Nak);
            }

            regs.int_fg().write(|w| {
                w.set_uif_bus_rst__uif_detect(true);
                w.set_uif_transfer(true);
                w.set_uif_suspend(true);
                w.set_uif_fifo_ov(true);
            });
            inner.powered = true;
        });

        set_usb_pins(true);
        regs.udev_ctrl().write(|w| {
            w.set_ud_port_en(true);
            w.set_ud_pd_dis(true);
        });
        regs.ctrl().write(|w| {
            w.set_uc_dma_en(true);
            w.set_uc_int_busy(true);
            w.set_uc_dev_pu_en(true);
        });
        regs.int_en().write(|_| {});
    }

    async fn disable(&mut self) {
        quiesce_hardware();
    }

    async fn poll(&mut self) -> Event {
        if !self.inited {
            self.inited = true;
            return Event::PowerDetected;
        }
        poll_fn(|_| {
            with_state(|inner| {
                service_interrupt(inner);
                if inner.events & EVT_RESET != 0 {
                    inner.events &= !EVT_RESET;
                    return Poll::Ready(Event::Reset(Speed::Full));
                }
                if inner.events & EVT_SUSPEND != 0 {
                    inner.events &= !EVT_SUSPEND;
                    return Poll::Ready(Event::Suspend);
                }
                if inner.events & EVT_RESUME != 0 {
                    inner.events &= !EVT_RESUME;
                    return Poll::Ready(Event::Resume);
                }
                if inner.ep0_setup {
                    inner.ep0_setup = false;
                    self.control_gen = inner.ep0_generation;
                    return Poll::Ready(Event::Setup(inner.ep0_setup_packet));
                }
                if inner.powered && inner.ep0_state == Ep0State::Idle {
                    set_response(0, Direction::Out, Response::Ack);
                }
                Poll::Pending
            })
        })
        .await
    }

    fn control_max_packet_size(&self) -> usize {
        self.max_packet_size
    }

    async fn control_data_out(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let generation = self.control_gen;
        let mut offset = 0;
        while offset < buf.len() {
            let n = poll_fn(|_| {
                with_state(|inner| {
                    service_interrupt(inner);
                    if !inner.ep0_current(generation) || hardware_setup_pending() {
                        return Poll::Ready(Err(EndpointError::Disabled));
                    }
                    if !mask_has(inner.out_done, 0) {
                        inner.ep0_state = Ep0State::DataOut;
                        set_response(0, Direction::Out, Response::Ack);
                        return Poll::Pending;
                    }
                    mask_set(&mut inner.out_done, 0, false);
                    let len = usize::from(inner.out_len[0]);
                    if offset + len > buf.len() || len > self.max_packet_size {
                        return Poll::Ready(Err(EndpointError::BufferOverflow));
                    }
                    unsafe { read_volatile_bytes(inner.ep_dma_base[0], &mut buf[offset..offset + len]) };
                    compiler_fence(Ordering::SeqCst);
                    if hardware_setup_pending() {
                        return Poll::Ready(Err(EndpointError::Disabled));
                    }
                    flip_toggle(0, Direction::Out);
                    Poll::Ready(Ok(len))
                })
            })
            .await?;
            offset += n;
            if n < self.max_packet_size {
                break;
            }
        }
        Ok(offset)
    }

    async fn control_data_in(&mut self, data: &[u8], needs_zlp: bool) -> Result<(), EndpointDisabledError> {
        if data.is_empty() {
            self.send_ep0_in_packet(&[]).await?;
        } else {
            for chunk in data.chunks(self.max_packet_size) {
                self.send_ep0_in_packet(chunk).await?;
            }
            if needs_zlp && data.len().is_multiple_of(self.max_packet_size) {
                self.send_ep0_in_packet(&[]).await?;
            }
        }
        let generation = self.control_gen;
        with_state(|inner| {
            service_interrupt(inner);
            if !inner.ep0_current(generation) {
                return Err(EndpointDisabledError);
            }
            inner.ep0_state = Ep0State::DataOut;
            mask_set(&mut inner.out_done, 0, false);
            set_response(0, Direction::Out, Response::Ack);
            Ok(())
        })?;
        self.wait_ep0(Direction::Out).await?;
        self.enter_idle_if_current();
        Ok(())
    }

    async fn control_accept(&mut self) {
        if self.accept_status().await.is_ok() {
            self.enter_idle_if_current();
        }
    }

    async fn control_reject(&mut self) {
        let generation = self.control_gen;
        with_state(|inner| {
            service_interrupt(inner);
            if inner.ep0_current(generation) && !hardware_setup_pending() {
                inner.ep0_state = Ep0State::Stalled;
                set_response(0, Direction::In, Response::Stall);
                set_response(0, Direction::Out, Response::Stall);
            }
        });
    }

    async fn control_accept_set_address(&mut self, addr: u8) {
        if self.accept_status().await.is_ok() {
            let generation = self.control_gen;
            with_state(|inner| {
                service_interrupt(inner);
                if inner.ep0_current(generation) && !hardware_setup_pending() {
                    pac::USB.dev_ad().write(|w| w.set_mask_usb_addr(addr));
                    inner.ep0_state = Ep0State::Idle;
                    set_response(0, Direction::Out, Response::Ack);
                }
            });
        }
    }

    async fn endpoint_set_enabled(&mut self, ep_addr: EndpointAddress, enabled: bool) {
        let index = ep_addr.index();
        if index == 0 || index >= EP_COUNT {
            return;
        }
        let direction = ep_addr.direction();
        with_state(|inner| {
            let allocated = match direction {
                Direction::In => mask_has(inner.alloc_in, index),
                Direction::Out => mask_has(inner.alloc_out, index),
            };
            if !allocated {
                return;
            }
            if enabled {
                program_endpoint_mod_and_dma(inner, index);
                set_toggle(index, direction, false);
            }
            set_response(index, direction, Response::Nak);
            match direction {
                Direction::In => {
                    inner.in_generation[index] = inner.in_generation[index].wrapping_add(1);
                    mask_set(&mut inner.enabled_in, index, enabled);
                    mask_set(&mut inner.stalled_in, index, false);
                    mask_set(&mut inner.in_done, index, false);
                    mask_set(&mut inner.tx_busy, index, false);
                }
                Direction::Out => {
                    inner.out_generation[index] = inner.out_generation[index].wrapping_add(1);
                    mask_set(&mut inner.enabled_out, index, enabled);
                    mask_set(&mut inner.stalled_out, index, false);
                    mask_set(&mut inner.out_done, index, false);
                    mask_set(&mut inner.rx_busy, index, false);
                }
            }
        });
    }

    fn endpoint_is_enabled(&mut self, ep_addr: EndpointAddress) -> bool {
        let index = ep_addr.index();
        if index >= EP_COUNT {
            return false;
        }
        let direction = ep_addr.direction();
        with_state(|inner| match direction {
            Direction::In => inner.powered && mask_has(inner.enabled_in, index),
            Direction::Out => inner.powered && mask_has(inner.enabled_out, index),
        })
    }

    async fn endpoint_set_stalled(&mut self, ep_addr: EndpointAddress, stalled: bool) {
        set_endpoint_stalled(ep_addr, stalled);
    }

    fn endpoint_is_stalled(&mut self, ep_addr: EndpointAddress) -> bool {
        let index = ep_addr.index();
        index < EP_COUNT && endpoint_response(index, ep_addr.direction()) == Response::Stall
    }

    async fn remote_wakeup(&mut self) -> Result<(), Unsupported> {
        Err(Unsupported)
    }
}

fn set_endpoint_stalled(ep_addr: EndpointAddress, stalled: bool) {
    let index = ep_addr.index();
    if index >= EP_COUNT {
        return;
    }
    let direction = ep_addr.direction();
    with_state(|inner| {
        if index == 0 {
            if stalled {
                inner.ep0_state = Ep0State::Stalled;
                set_response(0, direction, Response::Stall);
            } else if endpoint_response(0, direction) == Response::Stall {
                set_toggle(0, direction, false);
                let response = match direction {
                    Direction::Out => {
                        mask_set(&mut inner.out_done, 0, false);
                        Response::Ack
                    }
                    Direction::In => {
                        mask_set(&mut inner.in_done, 0, false);
                        mask_set(&mut inner.tx_busy, 0, false);
                        Response::Nak
                    }
                };
                set_response(0, direction, response);
                let other = match direction {
                    Direction::In => Direction::Out,
                    Direction::Out => Direction::In,
                };
                if inner.ep0_state == Ep0State::Stalled && endpoint_response(0, other) != Response::Stall {
                    inner.ep0_state = Ep0State::Idle;
                }
            }
            return;
        }
        if !stalled {
            set_toggle(index, direction, false);
        }
        let response = if stalled { Response::Stall } else { Response::Nak };
        set_response(index, direction, response);
        match direction {
            Direction::In => {
                inner.in_generation[index] = inner.in_generation[index].wrapping_add(1);
                mask_set(&mut inner.stalled_in, index, stalled);
                mask_set(&mut inner.in_done, index, false);
                mask_set(&mut inner.tx_busy, index, false);
            }
            Direction::Out => {
                inner.out_generation[index] = inner.out_generation[index].wrapping_add(1);
                mask_set(&mut inner.stalled_out, index, stalled);
                mask_set(&mut inner.out_done, index, false);
                mask_set(&mut inner.rx_busy, index, false);
            }
        }
    });
}

pub enum In {}
pub enum Out {}

pub struct WchEndpoint<'d, D> {
    info: EndpointInfo,
    _phantom: PhantomData<(&'d mut [u8], D)>,
}

impl<D> WchEndpoint<'_, D> {
    fn new(info: EndpointInfo) -> Self {
        Self {
            info,
            _phantom: PhantomData,
        }
    }
}

impl<D> driver::Endpoint for WchEndpoint<'_, D> {
    fn info(&self) -> EndpointInfo {
        self.info
    }

    async fn wait_enabled(&mut self) {
        let index = self.info.addr.index();
        let direction = self.info.addr.direction();
        poll_fn(|_| {
            with_state(|inner| {
                service_interrupt(inner);
                let ready = match direction {
                    Direction::In => mask_has(inner.enabled_in, index) && !mask_has(inner.stalled_in, index),
                    Direction::Out => mask_has(inner.enabled_out, index) && !mask_has(inner.stalled_out, index),
                };
                if inner.powered && ready {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
        })
        .await;
    }

    fn is_enabled(&self) -> bool {
        let index = self.info.addr.index();
        let direction = self.info.addr.direction();
        with_state(|inner| match direction {
            Direction::In => inner.powered && mask_has(inner.enabled_in, index),
            Direction::Out => inner.powered && mask_has(inner.enabled_out, index),
        })
    }

    async fn set_stalled(&mut self, stalled: bool) {
        set_endpoint_stalled(self.info.addr, stalled);
    }

    fn is_stalled(&self) -> bool {
        endpoint_response(self.info.addr.index(), self.info.addr.direction()) == Response::Stall
    }
}

impl WchEndpoint<'_, Out> {
    async fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let index = self.info.addr.index();
        let mut generation = None;
        let (len, addr) = poll_fn(|_| {
            with_state(|inner| {
                service_interrupt(inner);
                if !inner.powered || !mask_has(inner.enabled_out, index) || mask_has(inner.stalled_out, index) {
                    return Poll::Ready(Err(EndpointError::Disabled));
                }
                let expected = *generation.get_or_insert(inner.out_generation[index]);
                if inner.out_generation[index] != expected {
                    return Poll::Ready(Err(EndpointError::Disabled));
                }
                if mask_has(inner.out_done, index) {
                    mask_set(&mut inner.out_done, index, false);
                    Poll::Ready(Ok((
                        usize::from(inner.out_len[index]),
                        inner.ep_buffer_addr(index, Direction::Out),
                    )))
                } else {
                    mask_set(&mut inner.rx_busy, index, true);
                    set_response(index, Direction::Out, Response::Ack);
                    Poll::Pending
                }
            })
        })
        .await?;

        if len > buf.len() || len > usize::from(self.info.max_packet_size) {
            return Err(EndpointError::BufferOverflow);
        }
        unsafe { read_volatile_bytes(addr, &mut buf[..len]) };
        Ok(len)
    }
}

impl driver::EndpointOut for WchEndpoint<'_, Out> {
    async fn read_transfer(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let mps = usize::from(self.info.max_packet_size);
        let mut offset = 0;
        while offset < buf.len() {
            let n = self.read_packet(&mut buf[offset..]).await?;
            offset += n;
            if n < mps {
                break;
            }
        }
        Ok(offset)
    }
}

impl WchEndpoint<'_, In> {
    async fn write_packet(&mut self, buf: &[u8]) -> Result<(), EndpointError> {
        let index = self.info.addr.index();
        if buf.len() > usize::from(self.info.max_packet_size) {
            return Err(EndpointError::BufferOverflow);
        }

        let mut generation = None;
        let addr = poll_fn(|_| {
            with_state(|inner| {
                service_interrupt(inner);
                if !inner.powered || !mask_has(inner.enabled_in, index) || mask_has(inner.stalled_in, index) {
                    return Poll::Ready(Err(EndpointError::Disabled));
                }
                let expected = *generation.get_or_insert(inner.in_generation[index]);
                if inner.in_generation[index] != expected {
                    return Poll::Ready(Err(EndpointError::Disabled));
                }
                if mask_has(inner.tx_busy, index) {
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(inner.ep_buffer_addr(index, Direction::In)))
                }
            })
        })
        .await?;
        let expected = generation.expect("poll_fn recorded generation");

        unsafe { write_volatile_bytes(addr, buf) };
        compiler_fence(Ordering::SeqCst);

        with_state(|inner| {
            service_interrupt(inner);
            if !inner.powered
                || !mask_has(inner.enabled_in, index)
                || mask_has(inner.stalled_in, index)
                || inner.in_generation[index] != expected
            {
                return Err(EndpointError::Disabled);
            }
            mask_set(&mut inner.in_done, index, false);
            mask_set(&mut inner.tx_busy, index, true);
            set_tx_len(index, buf.len() as u8);
            set_response(index, Direction::In, Response::Ack);
            Ok(())
        })?;

        poll_fn(|_| {
            with_state(|inner| {
                service_interrupt(inner);
                if !inner.powered
                    || !mask_has(inner.enabled_in, index)
                    || mask_has(inner.stalled_in, index)
                    || inner.in_generation[index] != expected
                {
                    Poll::Ready(Err(EndpointError::Disabled))
                } else if mask_has(inner.in_done, index) {
                    mask_set(&mut inner.in_done, index, false);
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
        })
        .await
    }
}

impl driver::EndpointIn for WchEndpoint<'_, In> {
    async fn write_transfer(&mut self, buf: &[u8], needs_zlp: bool) -> Result<(), EndpointError> {
        let mps = usize::from(self.info.max_packet_size);
        if buf.is_empty() {
            return self.write_packet(&[]).await;
        }
        for chunk in buf.chunks(mps) {
            self.write_packet(chunk).await?;
        }
        if needs_zlp && buf.len().is_multiple_of(mps) {
            self.write_packet(&[]).await?;
        }
        Ok(())
    }
}
