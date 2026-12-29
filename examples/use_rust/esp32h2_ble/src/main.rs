#![no_std]
#![no_main]

mod keymap;
#[macro_use]
mod macros;
#[cfg(feature = "ota")]
#[path = "../../esp_ota.rs"]
mod ota;
#[cfg(not(feature = "ota"))]
mod vial;

use bt_hci::controller::ExternalController;
use embassy_executor::Spawner;
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::rng::TrngSource;
use esp_hal::timer::timg::TimerGroup;
use esp_radio::ble::controller::BleConnector;
use rmk::ble::BleTransport;
use rmk::config::{BehaviorConfig, PositionalConfig, RmkConfig, StorageConfig};
use rmk::debounce::default_debouncer::DefaultDebouncer;
use rmk::host::HostService;
use rmk::keyboard::Keyboard;
use rmk::matrix::Matrix;
use rmk::processor::builtin::wpm::WpmProcessor;
use rmk::{KeymapData, initialize_keymap_and_storage, run_all};

use crate::keymap::*;

::esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(_s: Spawner) {
    // Initialize the peripherals and bluetooth controller
    esp_println::logger::init_logger_from_env();
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_alloc::heap_allocator!(size: 64 * 1024);
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);
    let _trng_source = TrngSource::new(peripherals.RNG, peripherals.ADC1);

    const BLE_CAPACITY: u8 = rmk::ble::calculate_esp_ble_capacity(0, rmk::ble::NUM_HOST_LINKS);
    let ble_config = esp_radio::ble::Config::default().with_max_connections(BLE_CAPACITY.into());
    let connector = BleConnector::new(peripherals.BT, ble_config).unwrap();
    let controller: ExternalController<_, 64> = ExternalController::new(connector);
    let central_addr = [0x18, 0xe2, 0x21, 0x80, 0xc0, 0xc7];

    // Initialize the flash
    #[cfg(not(feature = "ota"))]
    let flash = rmk::storage::async_flash_wrapper(esp_storage::FlashStorage::new(peripherals.FLASH));
    #[cfg(feature = "ota")]
    let device = core::cell::RefCell::new(esp_hal::flash::Flash::new(peripherals.FLASH, Default::default()).unwrap());
    #[cfg(feature = "ota")]
    let (flash, mut dfu) = ota::partitions(&device).unwrap();

    // Initialize the IO pins
    // Note: esp32h2 exposes GPIO0-15 and GPIO22-27 (GPIO16-21 don't exist)
    let (row_pins, col_pins) = config_matrix_pins_esp!(peripherals: peripherals, input: [GPIO6, GPIO7, GPIO10, GPIO11], output: [GPIO3, GPIO4, GPIO5]);

    // RMK config
    const UNLOCK: &[(u8, u8)] = &[(0, 0), (1, 1)];
    let storage_config = StorageConfig {
        #[cfg(not(feature = "ota"))]
        start_addr: 0x3f0000,
        num_sectors: 16,
        ..Default::default()
    };
    let rmk_config = RmkConfig {
        #[cfg(not(feature = "ota"))]
        vial_config: rmk::config::VialConfig::new(vial::VIAL_KEYBOARD_ID, vial::VIAL_KEYBOARD_DEF, UNLOCK),
        #[cfg(feature = "ota")]
        lock_config: rmk::config::LockConfig {
            unlock_keys: UNLOCK,
            ..Default::default()
        },
        storage_config,
        ..Default::default()
    };

    // Initialze keyboard stuffs
    // Initialize the storage and keymap
    let mut keymap_data = KeymapData::new(keymap::get_default_keymap());
    let mut behavior_config = BehaviorConfig::default();
    let per_key_config = PositionalConfig::default();
    let (keymap, mut storage) = initialize_keymap_and_storage(
        &mut keymap_data,
        flash,
        &storage_config,
        &mut behavior_config,
        &per_key_config,
    )
    .await;

    // Initialize the matrix and keyboard
    let debouncer = DefaultDebouncer::new();
    let mut matrix = Matrix::<_, _, _, ROW, COL, true>::new(row_pins, col_pins, debouncer);
    // let mut matrix = rmk::matrix::TestMatrix::<ROW, COL>::new();
    let mut keyboard = Keyboard::new(&keymap); // Initialize the light controller
    let host_service = HostService::new(&keymap, &rmk_config);

    let mut ble_transport = BleTransport::new(controller, central_addr, rmk_config).with_host_service(&host_service);
    let mut wpm_processor = WpmProcessor::new();

    #[cfg(feature = "ota")]
    run_all!(matrix, storage, ble_transport, wpm_processor, keyboard, dfu).await;
    #[cfg(not(feature = "ota"))]
    run_all!(matrix, storage, ble_transport, wpm_processor, keyboard).await;
}
