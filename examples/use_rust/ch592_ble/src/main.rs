#![no_std]
#![no_main]

mod ble;
mod board;
mod keymap;
mod usb;

use core::future::Future;
use core::pin::{Pin, pin};
use core::task::{Context, Poll, Waker};

use board::{Ch592DataFlash, Port, Pull, SysTickClock, WchInput, WchOutput};
use keymap::{COL, ROW};
use panic_halt as _;
use portable_atomic as _;
use qingke_rt::entry;
use rmk::ble::BleTransport;
use rmk::config::{BehaviorConfig, BleBatteryConfig, DeviceConfig, PositionalConfig, RmkConfig, StorageConfig};
use rmk::debounce::default_debouncer::DefaultDebouncer;
use rmk::keyboard::Keyboard;
use rmk::matrix::Matrix;
use rmk::storage::async_flash_wrapper;
use rmk::usb::UsbTransport;
use rmk::{KeymapData, initialize_keymap_and_storage, run_all};
use static_cell::StaticCell;
use usb::WchUsbDriver;
use wchble::hci::link::LinkExtras;
use wchble::hci::{BleResources, IdleHook, PeripheralConfig, SoftController, SoftRunner, peripheral, pump_and_poll};
use wchble::ll::ctrl::{
    FEATURE_LE_2M_PHY, FEATURE_LE_CSA2, FEATURE_LE_DATA_LENGTH_EXTENSION, FEATURE_LE_ENCRYPTION, feature_bits,
};
use wchble::rf::family::ch592::Ch592Aes;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{LinkRadio, PhyMode, Radio, new_radio_with_dma};

const LOCAL_FEATURES: [u8; 8] = feature_bits(&[
    FEATURE_LE_ENCRYPTION,
    FEATURE_LE_DATA_LENGTH_EXTENSION,
    FEATURE_LE_2M_PHY,
    FEATURE_LE_CSA2,
]);

/// Random static BLE address (little-endian; top two bits of last byte = 0b11).
const BLE_ADDR: [u8; 6] = [0x92, 0x59, 0x00, 0x4B, 0x4C, 0xC2];

/// Exact USB DMA arena for RMK's composite HID endpoints:
/// keyboard IN (8 B) + OUT (64 B RX slot) and composite IN (16 B).
const USB_DMA_BYTES: usize = usb::buffer_size(&[8, 16], 1);

static USB_DMA: StaticCell<[u8; USB_DMA_BYTES]> = StaticCell::new();
static RX_SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RADIO: StaticCell<wchble::rf::Backend> = StaticCell::new();
static BLE_RESOURCES: StaticCell<BleResources<Ch592Aes>> = StaticCell::new();
static KEYMAP_DATA: StaticCell<KeymapData<ROW, COL, { keymap::NUM_LAYER }>> = StaticCell::new();
static BEHAVIOR_CONFIG: StaticCell<BehaviorConfig> = StaticCell::new();
static POSITIONAL_CONFIG: StaticCell<PositionalConfig<ROW, COL>> = StaticCell::new();
static KEYMAP: StaticCell<rmk::keymap::KeyMap<'static>> = StaticCell::new();

struct RmkLinkExtras;

impl LinkExtras for RmkLinkExtras {
    type Aes = Ch592Aes;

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
) -> (
    &'static mut wchble::rf::Backend,
    SoftController,
    wchble::hci::PeripheralRunner<'static, Ch592Aes>,
) {
    let scratch = RX_SCRATCH.init(DmaBuf::zeroed());
    let resources = BleResources::init_in_place(BLE_RESOURCES.uninit());
    let radio = RADIO.init_with(|| new_radio_with_dma(&mut scratch.0).expect("radio DMA scratch"));
    radio.init(clock).expect("CH592 radio init");
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    assert!(radio.stop(clock), "CH592 radio stop failed");

    let (controller, mut runner) = peripheral(resources);
    let host_seed = board::seed_ble_entropy(runner.soft_mut());
    ble::seed_host_rng(&host_seed);
    runner.soft_mut().set_le_features(LOCAL_FEATURES);
    runner.soft_mut().ll.adv.chsel = true;
    runner.soft_mut().set_random_addr(BLE_ADDR);
    (radio, controller, runner)
}

#[inline(never)]
fn init_storage_and_keymap(
    storage_config: &StorageConfig,
) -> (
    &'static rmk::keymap::KeyMap<'static>,
    impl rmk::core_traits::Runnable + use<>,
) {
    let keymap_data = KEYMAP_DATA.init(KeymapData::new(keymap::get_default_keymap()));
    let behavior_config = BEHAVIOR_CONFIG.init(BehaviorConfig::default());
    let per_key_config = POSITIONAL_CONFIG.init(PositionalConfig::default());
    let flash = async_flash_wrapper(Ch592DataFlash::new());
    let (keymap, storage) = poll_to_completion(initialize_keymap_and_storage(
        keymap_data,
        flash,
        storage_config,
        behavior_config,
        per_key_config,
    ));
    (KEYMAP.init(keymap), storage)
}

#[inline(never)]
fn run_peripheral<F: Future>(
    runner: &mut wchble::hci::PeripheralRunner<'static, Ch592Aes>,
    radio: &mut wchble::rf::Backend,
    clock: &SysTickClock,
    app: Pin<&mut F>,
) {
    let mut idle = RmkIdle { app, clock };
    let mut extras = RmkLinkExtras;
    let _ = runner.run(
        radio,
        clock,
        &mut idle,
        &mut extras,
        PeripheralConfig::new(LOCAL_FEATURES),
    );
}

#[entry]
fn main() -> ! {
    board::init_clock_60mhz();
    let clock = SysTickClock;
    let (radio, controller, mut runner) = init_radio_and_ble(&clock);

    // Initialize RMK storage on the 32 KiB DataFlash before radio scheduling begins so
    // initial sector scans/erases never contend with BLE timing windows.
    let storage_config = StorageConfig {
        num_sectors: 8, // 8 * 1 KiB logical sectors in DataFlash
        ..Default::default()
    };
    let (keymap, mut storage) = init_storage_and_keymap(&storage_config);

    // 2x2 diode matrix avoiding SWD debug pins (PA13/PA14).
    let row_pins = [
        WchInput::new(Port::A, 4, Pull::Down),
        WchInput::new(Port::A, 5, Pull::Down),
    ];
    let col_pins = [WchOutput::new(Port::B, 4, false), WchOutput::new(Port::B, 7, false)];

    let rmk_config = RmkConfig {
        device_config: DeviceConfig {
            vid: 0x4c4b,
            pid: 0x4646,
            manufacturer: "RMK",
            product_name: "RMK CH592",
            ..DeviceConfig::default()
        },
        ble_battery_config: BleBatteryConfig::disabled(),
        storage_config,
    };

    let debouncer = DefaultDebouncer::new();
    let mut matrix = Matrix::<_, _, _, ROW, COL, true>::new(row_pins, col_pins, debouncer);
    let mut keyboard = Keyboard::new(keymap);
    let usb_driver = WchUsbDriver::new_polled(USB_DMA.init([0; USB_DMA_BYTES]));
    let mut usb_transport = UsbTransport::new(usb_driver, rmk_config.device_config.clone());
    let mut ble_transport = BleTransport::new(controller, BLE_ADDR, rmk_config);

    let mut app = pin!(run_all!(matrix, storage, usb_transport, ble_transport, keyboard));
    // Build the GATT attribute table and start USB before entering the radio loop,
    // keeping `Server::new_keyboard`'s temporary stack off the radio call chain.
    let mut cx = Context::from_waker(Waker::noop());
    let _ = app.as_mut().poll(&mut cx);

    run_peripheral(&mut runner, radio, &clock, app);
    loop {
        core::hint::spin_loop();
    }
}
