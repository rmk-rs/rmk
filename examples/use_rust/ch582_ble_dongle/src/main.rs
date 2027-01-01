#![no_std]
#![no_main]

#[path = "../../ch582_ble/src/ble.rs"]
mod ble;
#[path = "../../ch582_ble/src/board.rs"]
mod board;
#[path = "../../ch582_ble/src/usb.rs"]
mod usb;

use core::future::Future;
use core::pin::{Pin, pin};
use core::task::{Context, Poll, Waker};

use board::{Ch582DataFlash, SysTickClock};
use panic_halt as _;
use portable_atomic as _;
use qingke_rt::entry;
use rmk::config::{DeviceConfig, StorageConfig};
use rmk::dongle::{Dongle, DongleRouter};
use rmk::run_all;
use rmk::storage::{async_flash_wrapper, new_storage_without_keymap};
use rmk::usb::UsbTransport;
use static_cell::StaticCell;
use usb::WchUsbDriver;
use wchble::hci::link::LinkExtras;
use wchble::hci::{
    CentralConfig, CentralResources, CentralRunner, IdleHook, SoftController, SoftRunner, central, pump_and_poll,
};
use wchble::ll::ctrl::{
    FEATURE_LE_2M_PHY, FEATURE_LE_CSA2, FEATURE_LE_DATA_LENGTH_EXTENSION, FEATURE_LE_ENCRYPTION, feature_bits,
};
use wchble::rf::family::ch583::Ch583Aes;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{PhyMode, Radio, new_radio_with_dma};

const LOCAL_FEATURES: [u8; 8] = feature_bits(&[
    FEATURE_LE_ENCRYPTION,
    FEATURE_LE_DATA_LENGTH_EXTENSION,
    FEATURE_LE_2M_PHY,
    FEATURE_LE_CSA2,
]);

/// Random static BLE address (little-endian; top two bits of last byte = 0b11).
const BLE_ADDR: [u8; 6] = [0x82, 0x58, 0xD0, 0x4B, 0x4C, 0xC3];

/// Exact USB DMA arena:
/// - HID-only: keyboard IN (8 B) + OUT (64 B) and composite IN (16 B).
/// - With `vial`: adds Vial IN (32 B) + OUT (64 B) via bidirectional EP1-EP3.
#[cfg(not(feature = "vial"))]
const USB_DMA_BYTES: usize = usb::buffer_size(&[8, 16], 1);
#[cfg(feature = "vial")]
const USB_DMA_BYTES: usize = usb::buffer_size(&[8, 16, 32], 2);

static USB_DMA: StaticCell<[u8; USB_DMA_BYTES]> = StaticCell::new();
static RX_SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static CENTRAL_RESOURCES: StaticCell<CentralResources<Ch583Aes, 1>> = StaticCell::new();

struct RmkLinkExtras;

impl LinkExtras for RmkLinkExtras {
    type Aes = Ch583Aes;

    fn local_features(&self) -> [u8; 8] {
        LOCAL_FEATURES
    }

    fn allows_feature_request(&self) -> bool {
        true
    }
}

struct RmkIdle<'a, F: Future> {
    app: Pin<&'a mut F>,
    clock: &'a SysTickClock,
}

impl<F: Future> IdleHook for RmkIdle<'_, F> {
    fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, _deadline_us: Option<u32>) {
        usb::poll_hardware();
        pump_and_poll(soft, self.app.as_mut(), self.clock, until_us, 2_000, 4);
    }
}

#[inline(never)]
fn poll_to_completion<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

#[inline(never)]
fn init_radio_and_ble(
    clock: &SysTickClock,
) -> (wchble::rf::Backend, SoftController, CentralRunner<'static, Ch583Aes, 1>) {
    let scratch = RX_SCRATCH.init(DmaBuf::zeroed());
    let resources = CentralResources::init_in_place(CENTRAL_RESOURCES.uninit());
    let mut radio = new_radio_with_dma(&mut scratch.0).expect("radio DMA scratch");
    radio.init(clock).expect("CH582 radio init");
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    assert!(radio.stop(clock), "CH582 radio stop failed");

    let (controller, mut runner) = central(resources);
    let host_seed = board::seed_ble_entropy(runner.soft_mut());
    ble::seed_host_rng(&host_seed);
    runner.soft_mut().set_le_features(LOCAL_FEATURES);
    runner.soft_mut().set_random_addr(BLE_ADDR);
    (radio, controller, runner)
}

#[inline(never)]
fn init_storage(storage_config: StorageConfig) -> impl rmk::core_traits::Runnable + use<> {
    let flash = async_flash_wrapper(Ch582DataFlash::new());
    poll_to_completion(new_storage_without_keymap(flash, storage_config))
}

#[inline(never)]
fn run_central<F: Future>(
    runner: &mut CentralRunner<'static, Ch583Aes, 1>,
    radio: &mut wchble::rf::Backend,
    clock: &SysTickClock,
    app: Pin<&mut F>,
) {
    let mut idle = RmkIdle { app, clock };
    let mut extras = RmkLinkExtras;
    // SAFETY: `CENTRAL_RESOURCES` and `RX_SCRATCH` are `'static`, and `main`
    // enters an infinite spin loop if `run` ever returns on `RadioFault` so
    // the radio and DMA buffers are never reused after an unconfirmed stop.
    let _ = unsafe { runner.run(radio, clock, &mut idle, &mut extras, CentralConfig::new(LOCAL_FEATURES)) };
}

#[entry]
fn main() -> ! {
    board::init_clock_60mhz();
    let clock = SysTickClock;
    let (mut radio, controller, mut runner) = init_radio_and_ble(&clock);

    // Initialize DataFlash storage before radio scheduling starts.
    let storage_config = StorageConfig {
        num_sectors: 4, // 4 * 1 KiB logical sectors for the single keyboard bond
        ..Default::default()
    };
    let mut storage = init_storage(storage_config);

    let device_config = DeviceConfig {
        vid: 0x4c4b,
        pid: 0x4644,
        manufacturer: "RMK",
        product_name: "RMK CH582 Dongle",
        ..DeviceConfig::default()
    };

    let router = DongleRouter::new();
    let usb_driver = WchUsbDriver::new_polled(USB_DMA.init([0; USB_DMA_BYTES]));
    let mut usb_transport = UsbTransport::new(usb_driver, device_config).with_dongle_router(&router);
    let mut dongle = Dongle::new(controller, BLE_ADDR, &router);

    let mut app = pin!(run_all!(usb_transport, dongle, storage));
    let mut cx = Context::from_waker(Waker::noop());
    let _ = app.as_mut().poll(&mut cx);

    run_central(&mut runner, &mut radio, &clock, app);
    loop {
        core::hint::spin_loop();
    }
}
