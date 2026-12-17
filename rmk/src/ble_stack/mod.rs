//! Shared BLE radio & TrouBLE stack primitives used by host BLE (`ble`),
//! BLE split (`split`), and dongle (`dongle`).

#[cfg(feature = "shorter_conn_interval")]
use bt_hci::cmd::le::LeConnectionRateRequest;
#[cfg(not(feature = "ext_adv"))]
use bt_hci::cmd::le::LeSetScanParams;
#[cfg(feature = "subrating")]
use bt_hci::cmd::le::LeSubrateRequest;
#[cfg(feature = "ext_adv")]
use bt_hci::cmd::le::{
    LeClearAdvSets, LeExtCreateConn, LeReadNumberOfSupportedAdvSets, LeSetAdvSetRandomAddr, LeSetExtAdvData,
    LeSetExtAdvParams, LeSetExtScanParams, LeSetExtScanResponseData,
};
use bt_hci::cmd::le::{LeReadLocalSupportedFeatures, LeReadPhy, LeSetPhy};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
use bt_hci::param::{Error as HciError, PhyKind};
use embassy_sync::signal::Signal;
use embassy_time::Timer;
use trouble_host::prelude::*;

pub(crate) mod adv;
#[cfg(all(feature = "_nrf_ble", target_arch = "arm", target_os = "none"))]
mod p256;
pub(crate) mod profile;
pub(crate) mod rng;
#[cfg(any(feature = "split", feature = "dongle"))]
pub(crate) mod scan;

#[cfg(feature = "dongle")]
pub(crate) const DONGLE_EVENT_SERVICE_UUID: u128 = 0x11b64cc4_93a2_470f_8311_c44fdc48c43c;
#[cfg(feature = "dongle")]
pub(crate) const DONGLE_EVENT_CHAR_UUID: u128 = 0xd171ca7c_971b_41a4_b717_dad40b9582e3;
#[cfg(all(feature = "dongle", feature = "custom_message"))]
pub(crate) const CUSTOM_TO_DONGLE_UUID: u128 = 0x5f2a7c16_9b3e_4a51_8d76_2c1e4b8a6f03;
#[cfg(all(feature = "dongle", feature = "custom_message"))]
pub(crate) const CUSTOM_TO_KEYBOARD_UUID: u128 = 0x5f2a7c17_9b3e_4a51_8d76_2c1e4b8a6f03;

/// Additional HCI commands required for extended advertising.
#[doc(hidden)]
#[cfg(feature = "ext_adv")]
pub trait ExtAdvCmds:
    for<'t> ControllerCmdSync<LeSetExtAdvData<'t>>
    + ControllerCmdSync<LeClearAdvSets>
    + ControllerCmdSync<LeSetExtAdvParams>
    + ControllerCmdSync<LeSetAdvSetRandomAddr>
    + ControllerCmdSync<LeReadNumberOfSupportedAdvSets>
    + for<'t> ControllerCmdSync<LeSetExtScanResponseData<'t>>
{
}

#[cfg(feature = "ext_adv")]
impl<T> ExtAdvCmds for T where
    T: for<'t> ControllerCmdSync<LeSetExtAdvData<'t>>
        + ControllerCmdSync<LeClearAdvSets>
        + ControllerCmdSync<LeSetExtAdvParams>
        + ControllerCmdSync<LeSetAdvSetRandomAddr>
        + ControllerCmdSync<LeReadNumberOfSupportedAdvSets>
        + for<'t> ControllerCmdSync<LeSetExtScanResponseData<'t>>
{
}

#[cfg(not(feature = "ext_adv"))]
#[doc(hidden)]
pub trait ExtAdvCmds {}

#[cfg(not(feature = "ext_adv"))]
impl<T> ExtAdvCmds for T {}

/// Additional HCI commands required for central scanning and connecting.
#[doc(hidden)]
#[cfg(feature = "ext_adv")]
pub trait CentralCmds: ControllerCmdSync<LeSetExtScanParams> + ControllerCmdAsync<LeExtCreateConn> {}

#[cfg(feature = "ext_adv")]
impl<T> CentralCmds for T where T: ControllerCmdSync<LeSetExtScanParams> + ControllerCmdAsync<LeExtCreateConn> {}

#[cfg(not(feature = "ext_adv"))]
#[doc(hidden)]
pub trait CentralCmds: ControllerCmdSync<LeSetScanParams> {}

#[cfg(not(feature = "ext_adv"))]
impl<T: ControllerCmdSync<LeSetScanParams>> CentralCmds for T {}

#[cfg(all(feature = "shorter_conn_interval", feature = "_no_shorter_conn_interval"))]
compile_error!("You may not enable feature `shorter_conn_interval` on unsupported platforms!");

// SCI can fall back to subrating when both are enabled.
#[cfg(all(feature = "shorter_conn_interval", feature = "subrating"))]
pub(crate) trait RateCmds:
    ControllerCmdSync<LeConnectionRateRequest> + ControllerCmdAsync<LeSubrateRequest>
{
}
#[cfg(all(feature = "shorter_conn_interval", feature = "subrating"))]
impl<C: ControllerCmdSync<LeConnectionRateRequest> + ControllerCmdAsync<LeSubrateRequest>> RateCmds for C {}

#[cfg(all(feature = "shorter_conn_interval", not(feature = "subrating")))]
pub(crate) trait RateCmds: ControllerCmdSync<LeConnectionRateRequest> {}
#[cfg(all(feature = "shorter_conn_interval", not(feature = "subrating")))]
impl<C: ControllerCmdSync<LeConnectionRateRequest>> RateCmds for C {}

#[cfg(all(feature = "subrating", not(feature = "shorter_conn_interval")))]
pub(crate) trait RateCmds: ControllerCmdAsync<LeSubrateRequest> {}
#[cfg(all(feature = "subrating", not(feature = "shorter_conn_interval")))]
impl<C: ControllerCmdAsync<LeSubrateRequest>> RateCmds for C {}

#[cfg(not(any(feature = "subrating", feature = "shorter_conn_interval")))]
pub(crate) trait RateCmds {}
#[cfg(not(any(feature = "subrating", feature = "shorter_conn_interval")))]
impl<C> RateCmds for C {}

// Not inlined: `from_fn` builds the array in a local before returning it, and inlined that
// local stays in the BLE poll frame for as long as BLE runs.
#[inline(never)]
pub(crate) fn array_from_fn<T, const N: usize>(f: impl FnMut(usize) -> T) -> [T; N] {
    core::array::from_fn(f)
}

/// NoopHandler is used on the device which never scans,
/// such as a split peripheral or a normal keyboard.
pub(crate) struct NoopHandler;

impl EventHandler for NoopHandler {}

/// Latched by [`ble_task`] on its first poll, so the roles that drive the same
/// stack know the runner is about to pump it.
static STACK_STARTED: Signal<crate::RawMutex, ()> = Signal::new();

/// Wait until [`ble_task`] is up, plus a grace period. Polled because the
/// one-shot latch has multiple waiters.
pub(crate) async fn wait_for_stack_started() {
    while !STACK_STARTED.signaled() {
        Timer::after_millis(500).await;
    }
    Timer::after_millis(500).await;
}

/// Background task that pumps the BLE controller runner forever.
pub(crate) async fn ble_task<C: Controller, P: PacketPool, E: EventHandler>(mut runner: Runner<'_, C, P>, handler: &E) {
    STACK_STARTED.signal(());
    if let Err(e) = runner.run_with_handler(handler).await {
        error!("[ble_task] runner stopped, rebooting: {:?}", e);
        Timer::after_millis(100).await;
        crate::boot::reboot_keyboard();
    }
}

/// Set the connection PHY.
pub(crate) async fn update_ble_phy<P: PacketPool>(
    stack: &Stack<'_, impl Controller + ControllerCmdAsync<LeSetPhy> + ControllerCmdSync<LeReadPhy>, P>,
    conn: &Connection<'_, P>,
    phy: PhyKind,
) {
    if let Ok((tx_phy, rx_phy)) = conn.read_phy(stack).await
        && tx_phy == phy
        && rx_phy == phy
    {
        return;
    };

    for _ in 0..10 {
        match conn.set_phy(stack, phy).await {
            Err(BleHostError::BleHost(Error::Hci(error))) => {
                // A connection runs one link-layer control procedure at a time, so this
                // request fails until the one in progress finishes.
                if error == HciError::CONTROLLER_BUSY || error == HciError::DIFFERENT_TRANSACTION_COLLISION {
                    info!("[update_ble_phy] controller busy, retrying: {:?}", error);
                    embassy_time::Timer::after_millis(100).await;
                    continue;
                }
                error!("[update_ble_phy] HCI error: {:?}", error);
            }
            Err(e) => {
                error!("[update_ble_phy] error: {:?}", e);
            }
            Ok(_) => {
                info!("[update_ble_phy] PHY updated");
            }
        }
        return;
    }
    warn!("[update_ble_phy] controller stayed busy, giving up");
}

/// Update the connection parameters.
///
/// Returns whether the request reached the controller, so callers that mirror
/// the parameters in their own state don't record params that never landed.
pub(crate) async fn update_conn_params<
    'a,
    'b,
    C: Controller + ControllerCmdSync<LeReadLocalSupportedFeatures>,
    P: PacketPool,
>(
    stack: &Stack<'a, C, P>,
    conn: &Connection<'b, P>,
    params: &RequestedConnParams,
) -> bool {
    for _ in 0..10 {
        match conn.update_connection_params(stack, params).await {
            Err(BleHostError::BleHost(Error::Hci(error))) => {
                // A connection runs one link-layer control procedure at a time, so this
                // request fails until the one in progress finishes.
                if error == HciError::CONTROLLER_BUSY || error == HciError::DIFFERENT_TRANSACTION_COLLISION {
                    info!("[update_conn_params] controller busy, retrying: {:?}", error);
                    embassy_time::Timer::after_millis(100).await;
                    continue;
                }
                error!("[update_conn_params] HCI error: {:?}", error);
                return false;
            }
            Err(e) => {
                error!("[update_conn_params] BLE host error: {:?}", e);
                return false;
            }
            Ok(_) => return true,
        }
    }
    warn!("[update_conn_params] controller stayed busy, giving up");
    false
}

/// Request an SCI rate and propagate the error so the split link can fall back for legacy peers.
#[cfg(feature = "shorter_conn_interval")]
pub(crate) async fn update_conn_rate<C: Controller + ControllerCmdSync<LeConnectionRateRequest>, P: PacketPool>(
    stack: &Stack<'_, C, P>,
    conn: &Connection<'_, P>,
    params: &ConnectRateParams,
) -> Result<(), BleHostError<C::Error>> {
    let mut retries = 9;
    loop {
        let result = conn.request_connection_rate(stack, params).await;
        match &result {
            Err(BleHostError::BleHost(Error::Hci(error))) => {
                if matches!(
                    *error,
                    HciError::CONTROLLER_BUSY | HciError::DIFFERENT_TRANSACTION_COLLISION
                ) && retries > 0
                {
                    retries -= 1;
                    info!("[update_conn_rate] controller busy, retrying: {:?}", error);
                    embassy_time::Timer::after_millis(100).await;
                    continue;
                }
                if *error != HciError::UNSUPPORTED_REMOTE_FEATURE {
                    error!("[update_conn_rate] HCI error: {:?}", error);
                }
            }
            Err(e) => {
                #[cfg(feature = "defmt")]
                let e = defmt::Debug2Format(e);
                error!("[update_conn_rate] BLE host error: {:?}", e);
            }
            Ok(()) => {}
        }
        return result;
    }
}
