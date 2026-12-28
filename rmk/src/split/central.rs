#[cfg(not(feature = "_ble"))]
use embedded_io_async::{Read, Write};

#[cfg(feature = "dfu_split")]
pub use crate::split::dfu::UpdatePolicy;

/// Run the manager task of one serial split peripheral.
///
/// `matrix_config` describes the peripheral's matrix size and its position in the central's keymap.
///
/// BLE split peripherals are managed inside the BLE transport — pass one
/// [`PeripheralMatrixConfig`](crate::split::PeripheralMatrixConfig) per
/// peripheral to `BleTransport::new`.
#[cfg(not(feature = "_ble"))]
pub async fn run_peripheral_manager<S: Read + Write>(
    id: usize,
    receiver: S,
    matrix_config: crate::split::PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
) {
    use super::driver::PeripheralManager;
    use super::serial::SerialSplitDriver;

    assert!(
        id < crate::NUM_SPLIT_PERIPHERALS,
        "peripheral id {} exceeds NUM_SPLIT_PERIPHERALS ({}); set `[rmk] num_split_peripherals` in keyboard.toml",
        id,
        crate::NUM_SPLIT_PERIPHERALS
    );

    let split_serial_driver: SerialSplitDriver<S> = SerialSplitDriver::new(receiver);
    let peripheral_manager = PeripheralManager::new(
        split_serial_driver,
        id,
        matrix_config,
        #[cfg(feature = "dfu_split")]
        policy,
    );
    info!("Running peripheral manager {}", id);

    // A wired peripheral is connected for as long as its manager runs.
    // Wait for any previous session's disconnect release to finish before starting a new one.
    crate::state::wait_peripheral_released(id).await;
    crate::state::set_peripheral_matrix(id, matrix_config);
    crate::state::set_peripheral_connected(id, true);
    peripheral_manager.run().await;
    crate::state::set_peripheral_connected(id, false);
}
