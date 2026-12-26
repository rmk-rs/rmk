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
    use super::driver::{PeripheralKeys, PeripheralManager};
    use super::serial::SerialSplitDriver;

    let split_serial_driver: SerialSplitDriver<S> = SerialSplitDriver::new(receiver);
    let mut keys = PeripheralKeys::new(matrix_config);
    let peripheral_manager = PeripheralManager::new(
        split_serial_driver,
        id,
        &mut keys,
        #[cfg(feature = "dfu_split")]
        policy,
    );
    info!("Running peripheral manager {}", id);

    // A wired peripheral is connected for as long as its manager runs.
    crate::state::set_peripheral_connected(id, true);
    peripheral_manager.run().await;
    keys.release_all().await;
}
