use core::pin::Pin;

use bt_hci::cmd::le::{LeReadLocalSupportedFeatures, LeReadPhy, LeSetPhy};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
#[cfg(feature = "shorter_conn_interval")]
use bt_hci::param::Error as HciError;
use embassy_futures::select::{Either, Either3, select, select_slice, select3};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer, with_timeout};
use trouble_host::prelude::*;

use super::GattSplitMessage;
use crate::ble_stack::adv::Adv;
use crate::ble_stack::scan::{SPLIT_CENTRAL_SCAN_WINDOW, connect, scan_config, start_scan};
#[cfg(feature = "shorter_conn_interval")]
use crate::ble_stack::update_conn_rate;
use crate::ble_stack::{CentralCmds, RateCmds, update_ble_phy, wait_for_stack_started};
use crate::event::{EventSubscriber, SleepStateEvent, SubscribableEvent};
use crate::sleep::report_activity;
use crate::split::driver::{PeripheralManager, SplitDriverError, SplitReader, SplitWriter};
use crate::split::{PeripheralMatrixConfig, SPLIT_MESSAGE_MAX_SIZE, SplitMessage};
use crate::state::set_peripheral_connected;
use crate::storage::schema::{PeerAddress, StorageItem, StorageKey, StorageValue};
use crate::storage::{read, store_unchecked};

static PERIPHERAL_FOUND: Signal<crate::RawMutex, (u8, BdAddr)> = Signal::new();

/// One peripheral link's lifecycle, owned by [`scan_and_connect_peripherals`].
enum SlotState {
    /// Unknown address: discover the peripheral by scanning.
    NoAddr,
    /// Known address without a live session: connect the peripheral.
    Disconnected([u8; 6]),
    /// The link is up and handed to the slot's session task.
    Connected([u8; 6]),
}

// The split service and its two characteristics, declared by `#[gatt_service]`
// in `split::ble::peripheral` and discovered by UUID here.
const SPLIT_SERVICE_UUID: u128 = 0x4dd5fbaa_18e5_4b07_bf0a_353698659946;
const MESSAGE_TO_CENTRAL_UUID: u128 = 0x0e6313e3_bd0b_45c2_8d2e_37a2e8128bc3;
const MESSAGE_TO_PERIPHERAL_UUID: u128 = 0x4b3514fb_cae4_4d38_a097_3a2a3d1c3b9c;
#[cfg(feature = "custom_message")]
const CUSTOM_TO_CENTRAL_UUID: u128 = 0x5f2a7c14_9b3e_4a51_8d76_2c1e4b8a6f03;
#[cfg(feature = "custom_message")]
const CUSTOM_TO_PERIPHERAL_UUID: u128 = 0x5f2a7c15_9b3e_4a51_8d76_2c1e4b8a6f03;

/// Scan for peripheral addresses, connect them, and hand each connection to
/// that slot's session; sessions report back on `ended`.
pub(crate) async fn scan_and_connect_peripherals<'a, C: Controller + CentralCmds>(
    stack: &'a Stack<'_, C, DefaultPacketPool>,
    conns: &[Channel<NoopRawMutex, Connection<'a, DefaultPacketPool>, 1>; crate::NUM_SPLIT_PERIPHERALS],
    ended: &Channel<NoopRawMutex, usize, { crate::NUM_SPLIT_PERIPHERALS }>,
) {
    // Load each peripheral's stored address first.
    let mut peripheral_slots: [SlotState; crate::NUM_SPLIT_PERIPHERALS] = core::array::from_fn(|_| SlotState::NoAddr);
    for (id, slot) in peripheral_slots.iter_mut().enumerate() {
        if let Ok(Some(StorageValue::PeerAddress(peer))) = read(StorageKey::PeerAddress(id as u8)).await
            && peer.is_valid
        {
            *slot = SlotState::Disconnected(peer.address);
        }
    }

    let mut central = stack.central();
    wait_for_stack_started().await;
    loop {
        // Mark ended sessions `Disconnected`.
        while let Ok(id) = ended.try_receive() {
            if let SlotState::Connected(addr) = peripheral_slots[id] {
                peripheral_slots[id] = SlotState::Disconnected(addr);
            }
        }

        // Put every pending address in one accept list: the controller connects
        // to whichever peripheral answers first, so an absent one doesn't block
        // a present one for the whole timeout window.
        let mut pending: heapless::Vec<(usize, [u8; 6]), { crate::NUM_SPLIT_PERIPHERALS }> = heapless::Vec::new();
        for (id, slot) in peripheral_slots.iter().enumerate() {
            if let SlotState::Disconnected(addr) = slot {
                let _ = pending.push((id, *addr));
            }
        }
        if !pending.is_empty() {
            // If there're `Disconnected` peripherals, connect to them first.
            let targets: heapless::Vec<Address, { crate::NUM_SPLIT_PERIPHERALS }> =
                pending.iter().map(|(_, addr)| Address::random(*addr)).collect();
            let config = ConnectConfig {
                connect_params: default_split_conn_params(),
                scan_config: ScanConfig {
                    filter_accept_list: &targets,
                    ..scan_config(SPLIT_CENTRAL_SCAN_WINDOW)
                },
            };
            info!("Start connecting, {} peripheral(s) pending", pending.len());
            let connected = match with_timeout(Duration::from_secs(15), connect(&mut central, &config)).await {
                Ok(Ok(conn)) => {
                    let peer = conn.peer_address();
                    if let Some(&(id, addr)) = pending.iter().find(|(_, addr)| Address::random(*addr) == peer) {
                        info!("Connected to peripheral {}", id);
                        peripheral_slots[id] = SlotState::Connected(addr);
                        conns[id].send(conn).await;
                    } else {
                        warn!("Connected peer {:?} matches no pending slot", peer.addr);
                    }
                    true
                }
                Ok(Err(e)) => {
                    error!("Connect error: {:?}", e);
                    Timer::after_millis(500).await;
                    false
                }
                Err(_) => {
                    // None answered.
                    if crate::state::current_sleep_state() {
                        warn!("Connect timeout while asleep, keeping {} address(es)", pending.len());
                    } else {
                        warn!("Connect timeout, clearing {} address(es)", pending.len());
                        for &(id, _) in &pending {
                            peripheral_slots[id] = SlotState::NoAddr;
                        }
                    }
                    false
                }
            };
            // If connecting to the peripheral failed, and the central is sleeping,
            // don't keep connecting, just wait.
            if !connected {
                wait_until_wakeup(ended).await;
            }
        } else if peripheral_slots.iter().all(|s| matches!(s, SlotState::Connected(_))) {
            // All peripherals are connected: wait until a session ends.
            ended.ready_to_receive().await;
        } else if crate::state::current_sleep_state() {
            // There's empty peripheral slot, and the central is sleeping,
            // don't scanning, just wait.
            wait_until_wakeup(ended).await;
        } else {
            // Place the `NoAddr` peripherals by scanning for them.
            info!("Start scanning peripherals");
            let session = start_scan(stack, SPLIT_CENTRAL_SCAN_WINDOW, &[]).await;
            let event = with_timeout(
                Duration::from_secs(30),
                select(PERIPHERAL_FOUND.wait(), ended.ready_to_receive()),
            )
            .await;
            // Wait until the controller has confirmed the stop: it refuses an
            // initiator until then.
            session.stop().await;
            info!("Stop scanning");
            if let Ok(Either::First((id, addr))) = event {
                // The id comes off the air — bounds-check it. Keep the first
                // address seen for a slot; an occupied slot is cleared only
                // when connecting to it times out.
                match peripheral_slots.get_mut(id as usize) {
                    Some(slot) if matches!(slot, SlotState::NoAddr) => {
                        let addr = addr.into_inner();
                        info!("Scanned new peripheral {:?}", addr);
                        *slot = SlotState::Disconnected(addr);
                        store_unchecked(StorageItem::PeerAddress(PeerAddress::new(id, true, addr))).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn wait_until_wakeup(ended: &Channel<NoopRawMutex, usize, { crate::NUM_SPLIT_PERIPHERALS }>) {
    while crate::state::current_sleep_state() {
        if with_timeout(Duration::from_secs(1), ended.ready_to_receive())
            .await
            .is_ok()
        {
            return;
        }
    }
}

// When no peripheral address is saved, the central should first scan for peripheral.
// This handler is used to handle the scan result.
pub(crate) struct ScanHandler;

impl ScanHandler {
    fn on_reports<'a>(&self, reports: impl Iterator<Item = (BdAddr, &'a [u8])>) {
        for (addr, data) in reports {
            let Some(Adv::SplitPeripheral { id }) = Adv::decode(data) else {
                continue;
            };
            info!("Found split peripheral: id={:?}, addr={:?}", id, addr);
            PERIPHERAL_FOUND.signal((id, addr));
            break;
        }
    }
}

impl EventHandler for ScanHandler {
    #[cfg(feature = "ext_adv")]
    fn on_ext_adv_reports(&self, it: bt_hci::param::LeExtAdvReportsIter<'_>) {
        self.on_reports(it.map_while(Result::ok).map(|report| (report.addr, report.data)));
    }

    fn on_adv_reports(&self, it: LeAdvReportsIter<'_>) {
        self.on_reports(it.map_while(Result::ok).map(|report| (report.addr, report.data)));
    }
}

/// Serve every peripheral slot: take each link established by
/// [`scan_and_connect_peripherals`], run the split session over it until it ends, and
/// report back so the radio reconnects or rediscovers the peripheral.
pub(crate) async fn run_peripheral_sessions<
    'a,
    C: Controller
        + ControllerCmdAsync<LeSetPhy>
        + ControllerCmdSync<LeReadPhy>
        + ControllerCmdSync<LeReadLocalSupportedFeatures>
        + RateCmds,
>(
    conns: &[Channel<NoopRawMutex, Connection<'a, DefaultPacketPool>, 1>; crate::NUM_SPLIT_PERIPHERALS],
    ended: &Channel<NoopRawMutex, usize, { crate::NUM_SPLIT_PERIPHERALS }>,
    stack: &'a Stack<'_, C, DefaultPacketPool>,
    matrix_configs: &[PeripheralMatrixConfig; crate::NUM_SPLIT_PERIPHERALS],
) -> ! {
    trace!("SPLIT_MESSAGE_MAX_SIZE: {}", SPLIT_MESSAGE_MAX_SIZE);
    let mut sessions = crate::ble_stack::array_from_fn::<_, { crate::NUM_SPLIT_PERIPHERALS }>(|id| {
        async move {
            loop {
                let conn = conns[id].receive().await;
                set_peripheral_connected(id, true);
                if let Err(e) = run_central_manager_task(id, stack, &conn, matrix_configs[id]).await {
                    error!("BLE central error: {:?}", e);
                }
                set_peripheral_connected(id, false);
                // Dropping the last handle files a disconnect request that the stack
                // runner serves on its own; the pause lets that finish and lets the
                // peripheral advertise again, so the reconnect finds a clean state.
                drop(conn);
                Timer::after_millis(500).await;
                ended.send(id).await;
            }
        }
    });
    // Pinned in place, like the host workers in `run_ble_keyboard`.
    // SAFETY: shadowed, so the array is never moved again.
    let sessions = unsafe { Pin::new_unchecked(&mut sessions) };
    select_slice(sessions).await;
    unreachable!("peripheral sessions run forever")
}

/// Default connection parameters for the central <-> peripheral connection.
fn default_split_conn_params() -> RequestedConnParams {
    RequestedConnParams {
        min_connection_interval: Duration::from_micros(7500),
        max_connection_interval: Duration::from_micros(7500),
        max_latency: 30, // 232.5ms, same as the awake subrate params
        supervision_timeout: Duration::from_secs(6),
        ..Default::default()
    }
}

/// Connection parameters for the central <-> peripheral connection while the central sleeps.
#[cfg(not(feature = "subrating"))]
fn sleep_split_conn_params() -> RequestedConnParams {
    if crate::state::active_transport().is_some() {
        RequestedConnParams {
            min_connection_interval: Duration::from_millis(20),
            max_connection_interval: Duration::from_millis(20),
            max_latency: 200, // 4s
            supervision_timeout: Duration::from_secs(15),
            ..Default::default()
        }
    } else {
        RequestedConnParams {
            min_connection_interval: Duration::from_millis(200),
            max_connection_interval: Duration::from_millis(200),
            max_latency: 20, // ~4s
            supervision_timeout: Duration::from_secs(15),
            ..Default::default()
        }
    }
}

// Measurements on nrf52840 for subrate request parameters:
//    |-------+------+-----+------+---------+------------|---------|
//    |   HCL | [ms] |  SF | [ms] | IC [µA] |  KPL [ms]  | IP [µA] |
//    |-------+------+-----+------+---------+------------|---------|
//    |    60 |  450 |  10 |   75 |      80 |  41 /   82 |      21 |
//    |    30 |  225 |  30 |  225 |      75 | 116 /  232 |      21 |
// ==>|    60 |  450 |  30 |  225 |      59 | 116 /  232 |      21 |<== Connected Sleep
//    |   180 | 1350 |  30 |  225 |      48 | 116 /  232 |      21 |
//    |   300 | 2250 |  30 |  225 |      48 | 116 /  232 |      21 |
//    |    30 |  225 |  60 |  450 |      63 | 228 /  457 |      21 |
//    |    60 |  450 |  60 |  450 |      48 | 228 /  457 |      21 |
//    |   180 | 1350 |  60 |  450 |      39 | 228 /  457 |      21 |
//    |   300 | 2250 |  60 |  450 |      34 | 228 /  457 |      21 |
//    |   300 | 2250 | 120 |  900 |      32 | 453 /  907 |      21 |
// ==>| no HC |      | 100 |  750 |      24 | 378 /  757 |      21 |<== Disconnected Sleep
//    | no HC |      | 125 |  937 |      22 | 472 /  945 |      21 |
//    | no HC |      | 250 | 1875 |      21 | 941 / 1882 |      24 |
//    |-------+------+-----+------+---------+------------|---------|
//    HCL .. Host Connection max latency (host <-> central, assumes 7.5ms interval)
//    SF ... Subrate Factor split connection
//    IC ... Central average current
//    KPL .. Key Press latency (mean/worst)
//    IP ... Peripheral average current
//
//
// In active mode without pressing any key, the peripheral current depends on the max
// latency of the split connection:
//    | max_latency |  [ms] | min_timeout [ms] | IP [µA] |
//    |-------------+-------+------------------+---------|
//    |          10 |    75 |              165 |      72 |
// ==>|          30 |   225 |              465 |      38 |<== Default Params
//    |          60 |   450 |              915 |      30 |
//    |         300 |  2250 |             4515 |      21 |
//    |-------------+-------+------------------+---------|

#[cfg(any(feature = "subrating", feature = "shorter_conn_interval"))]
const SLEEP_HOST_CONN_SUBRATE: u16 = 30;
#[cfg(any(feature = "subrating", feature = "shorter_conn_interval"))]
const SLEEP_NO_HOST_SUBRATE: u16 = 100;

// In some cases, the subrate request procedure does not complete with only one continuation.
#[cfg(any(feature = "subrating", feature = "shorter_conn_interval"))]
const SLEEP_CONTINUATION_NUMBER: u16 = 2;

#[cfg(any(feature = "subrating", feature = "shorter_conn_interval"))]
const fn calc_max_latency(subrate_max: u16) -> u16 {
    // BLE spec requires: Subrate_Max * (Max_Latency + 1) <= 500.
    // We use 250 here to tolerant clock drift(max 500 ppm).
    (250 / subrate_max) - 1
}

#[cfg(feature = "subrating")]
mod subrating {
    use bt_hci::cmd::le::{LeSubrateRequest, LeSubrateRequestParams};
    use bt_hci::controller::ControllerCmdAsync;
    use bt_hci::param::Error as HciError;
    use trouble_host::prelude::*;

    pub(crate) async fn update_subrate_factor<C: Controller + ControllerCmdAsync<LeSubrateRequest>, P: PacketPool>(
        stack: &Stack<'_, C, P>,
        params: LeSubrateRequestParams,
    ) -> bool {
        for _ in 0..10 {
            let subrate_request = LeSubrateRequest::from(params);
            match stack.async_command(subrate_request).await {
                Ok(_) => {
                    debug!("[update_subrate_factor] requested {:?}", params);
                    return true;
                }
                Err(BleHostError::BleHost(Error::Hci(error))) => {
                    // A connection runs one link-layer control procedure at a time, and
                    // a fresh one is still running its own.
                    if error == HciError::CONTROLLER_BUSY || error == HciError::DIFFERENT_TRANSACTION_COLLISION {
                        info!("[update_subrate_factor] controller busy, retrying: {:?}", error);
                        embassy_time::Timer::after_millis(100).await;
                        continue;
                    }
                    if error == HciError::UNKNOWN_CONN_IDENTIFIER {
                        error!("[update_subrate_factor] stale split link, rebooting");
                        embassy_time::Timer::after_millis(100).await;
                        crate::boot::reboot_keyboard();
                    }
                    error!("[update_subrate_factor] HCI error: {:?}", error);
                    return false;
                }
                Err(e) => {
                    error!("[update_subrate_factor] BLE host error: {:?}", e);
                    return false;
                }
            }
        }
        warn!("[update_subrate_factor] controller stayed busy, giving up");
        false
    }
}

/// Request the split rate for the current sleep state, with a legacy fallback for peers without SCI.
///
/// Returns whether the request reached the controller, so callers that mirror the
/// state don't record a rate that never landed.
async fn apply_split_rate<
    'b,
    's: 'b,
    C: Controller + ControllerCmdSync<LeReadLocalSupportedFeatures> + RateCmds,
    P: PacketPool,
>(
    stack: &'b Stack<'s, C, P>,
    conn: &Connection<'b, P>,
    sleeping: bool,
) -> bool {
    #[cfg(any(feature = "subrating", feature = "shorter_conn_interval"))]
    {
        let subrate = if !sleeping {
            1
        } else if crate::state::active_transport().is_some() {
            SLEEP_HOST_CONN_SUBRATE
        } else {
            SLEEP_NO_HOST_SUBRATE
        };
        let max_latency = if sleeping { calc_max_latency(subrate) } else { 30 };
        let continuation_number = if sleeping { SLEEP_CONTINUATION_NUMBER } else { 0 };
        let supervision_timeout_secs: u32 = if sleeping { 15 } else { 6 };

        #[cfg(feature = "shorter_conn_interval")]
        {
            // Sleep uses 7.5ms so the subrate event cap still allows the existing idle window.
            let interval = Duration::from_micros(if sleeping { 7500 } else { 1250 });
            let params = ConnectRateParams {
                min_connection_interval: interval,
                max_connection_interval: interval,
                subrate_min: subrate,
                subrate_max: subrate,
                // Keep the ~225ms peripheral idle window at 1.25ms.
                max_latency: if sleeping { max_latency } else { 180 },
                continuation_number,
                supervision_timeout: Duration::from_secs(u64::from(supervision_timeout_secs)),
                min_ce_length: Duration::from_secs(0),
                max_ce_length: Duration::from_secs(0),
            };
            match update_conn_rate(stack, conn, &params).await {
                Ok(()) => return true,
                Err(BleHostError::BleHost(Error::Hci(HciError::UNSUPPORTED_REMOTE_FEATURE))) => {}
                Err(_) => return false,
            }
        }

        #[cfg(feature = "subrating")]
        {
            let params = bt_hci::cmd::le::LeSubrateRequestParams {
                handle: conn.handle(),
                subrate_min: subrate,
                subrate_max: subrate,
                max_latency,
                continuation_number,
                supervision_timeout: bt_hci::param::Duration::from_secs(supervision_timeout_secs),
            };
            subrating::update_subrate_factor(stack, params).await
        }
    }

    #[cfg(not(feature = "subrating"))]
    {
        let params = if sleeping {
            sleep_split_conn_params()
        } else {
            default_split_conn_params()
        };
        crate::ble_stack::update_conn_params(stack, conn, &params).await
    }
}

async fn run_central_manager_task<
    'b,
    's: 'b,
    C: Controller
        + ControllerCmdAsync<LeSetPhy>
        + ControllerCmdSync<LeReadPhy>
        + ControllerCmdSync<LeReadLocalSupportedFeatures>
        + RateCmds,
    P: PacketPool,
>(
    id: usize,
    stack: &'b Stack<'s, C, P>,
    conn: &Connection<'b, P>,
    matrix_config: PeripheralMatrixConfig,
) -> Result<(), BleHostError<C::Error>> {
    let client = GattClient::<C, P, 10>::new(stack, conn).await?;

    // Split link uses 2M PHY always.
    update_ble_phy(stack, conn, PhyKind::Le2M).await;

    info!("Updating connection parameters for peripheral");
    #[cfg(not(feature = "shorter_conn_interval"))]
    crate::ble_stack::update_conn_params(stack, conn, &default_split_conn_params()).await;
    // A connection cannot open below 7.5ms, so the shorter interval is a request of
    // its own once the link is up.
    #[cfg(feature = "shorter_conn_interval")]
    apply_split_rate(stack, conn, false).await;

    let (Either3::First(e) | Either3::Second(e) | Either3::Third(e)) = select3(
        ble_central_task(&client, conn),
        discover_and_run_manager(id, &client, matrix_config),
        update_conn_params_on_sleep_change(stack, conn),
    )
    .await;
    e
}

async fn ble_central_task<'a, C: Controller + ControllerCmdAsync<LeSetPhy>, P: PacketPool>(
    client: &GattClient<'a, C, P, 10>,
    conn: &Connection<'a, P>,
) -> Result<(), BleHostError<C::Error>> {
    // Watch for the disconnect; draining the other events keeps the small
    // per-connection queue from sitting full and dropping it.
    let conn_events = async {
        loop {
            if let ConnectionEvent::Disconnected { reason } = conn.next().await {
                info!("Connection lost: {:?}", reason);
                break;
            }
        }
    };

    match select(client.task(), conn_events).await {
        Either::First(e) => e,
        Either::Second(()) => Ok(()),
    }
}

/// Discover the split service on the connected peripheral, then run its
/// [`PeripheralManager`] over the GATT link.
async fn discover_and_run_manager<C: Controller + ControllerCmdAsync<LeSetPhy>, P: PacketPool>(
    id: usize,
    client: &GattClient<'_, C, P, 10>,
    matrix_config: PeripheralMatrixConfig,
) -> Result<(), BleHostError<C::Error>> {
    let services = client
        .services_by_uuid(&Uuid::new_long(SPLIT_SERVICE_UUID.to_le_bytes()))
        .await?;
    info!("Services found");
    let Some(service) = services.first() else {
        return Ok(());
    };
    let message_to_central = client
        .characteristic_by_uuid::<GattSplitMessage>(service, &Uuid::new_long(MESSAGE_TO_CENTRAL_UUID.to_le_bytes()))
        .await?;
    info!("Message to central found");
    let message_to_peripheral = client
        .characteristic_by_uuid::<GattSplitMessage>(service, &Uuid::new_long(MESSAGE_TO_PERIPHERAL_UUID.to_le_bytes()))
        .await?;
    info!("Subscribing notifications");
    let listener = client.subscribe(&message_to_central, false).await?;
    let split_ble_driver = BleSplitCentralDriver {
        listener,
        message_to_peripheral,
        client,
    };
    #[cfg(not(feature = "custom_message"))]
    PeripheralManager::new(split_ble_driver, id, matrix_config).run().await;
    // A peripheral built without `custom_message` has no such characteristics;
    #[cfg(feature = "custom_message")]
    {
        use postcard::experimental::max_size::MaxSize;

        use crate::custom_message::{CustomMessage, CustomMessageTarget, forward, send};
        use crate::event::publish_event;

        let to_central = client
            .characteristic_by_uuid::<heapless::Vec<u8, { CustomMessage::POSTCARD_MAX_SIZE }>>(
                service,
                &Uuid::new_long(CUSTOM_TO_CENTRAL_UUID.to_le_bytes()),
            )
            .await
            .ok();
        let to_peripheral = client
            .characteristic_by_uuid::<heapless::Vec<u8, { CustomMessage::POSTCARD_MAX_SIZE }>>(
                service,
                &Uuid::new_long(CUSTOM_TO_PERIPHERAL_UUID.to_le_bytes()),
            )
            .await
            .ok();
        let mut incoming = match &to_central {
            Some(characteristic) => Some(client.subscribe(characteristic, false).await?),
            None => None,
        };

        let from_peripheral = async {
            match incoming.as_mut() {
                None => core::future::pending().await,
                Some(listener) => loop {
                    let notification = listener.next().await;
                    match postcard::from_bytes::<CustomMessage>(notification.as_ref()) {
                        // A central is the one board with links on both sides: it relays
                        // what is headed past it and delivers what names it.
                        Ok(message) => match message.target {
                            CustomMessageTarget::Dongle => send(message),
                            CustomMessageTarget::Central => publish_event(message),
                            CustomMessageTarget::Peripherals => (),
                        },
                        Err(_) => warn!("[split] undecodable custom message dropped"),
                    }
                },
            }
        };

        let to_this_peripheral = async {
            let Some(characteristic) = to_peripheral.as_ref() else {
                return core::future::pending().await;
            };
            forward(Some(CustomMessageTarget::Peripherals), async |encoded| {
                client
                    .write_characteristic_without_response(characteristic, encoded)
                    .await
            })
            .await
        };

        select3(
            PeripheralManager::new(split_ble_driver, id, matrix_config).run(),
            from_peripheral,
            to_this_peripheral,
        )
        .await;
    }
    info!("Peripheral manager stopped");
    Ok(())
}

/// [`SplitReader`]/[`SplitWriter`] over the peripheral's GATT link: reads are
/// notifications on `message_to_central`, writes go to `message_to_peripheral`.
struct BleSplitCentralDriver<'a, 'b, 'c, C: Controller + ControllerCmdAsync<LeSetPhy>, P: PacketPool> {
    listener: NotificationListener<'b, { trouble_host::config::GATT_CLIENT_NOTIFICATION_MTU }>,
    message_to_peripheral: Characteristic<GattSplitMessage>,
    client: &'c GattClient<'a, C, P, 10>,
}

impl<'a, 'b, 'c, C: Controller + ControllerCmdAsync<LeSetPhy>, P: PacketPool> SplitReader
    for BleSplitCentralDriver<'a, 'b, 'c, C, P>
{
    async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
        let data = self.listener.next().await;
        let message = postcard::from_bytes(data.as_ref()).map_err(|_| SplitDriverError::DeserializeError)?;
        debug!("Received split message: {:?}", message);

        // Key events from the peripheral count as activity for sleep management
        if matches!(message, SplitMessage::Key(_) | SplitMessage::Pointing(_)) {
            report_activity();
        }

        Ok(message)
    }
}

impl<'a, 'b, 'c, C: Controller + ControllerCmdAsync<LeSetPhy>, P: PacketPool> SplitWriter
    for BleSplitCentralDriver<'a, 'b, 'c, C, P>
{
    async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
        let gatt_msg = GattSplitMessage::try_from(message)?;
        if let Err(e) = self
            .client
            .write_characteristic_without_response(&self.message_to_peripheral, gatt_msg.as_gatt())
            .await
        {
            if let BleHostError::BleHost(Error::NotFound) = e {
                error!("Peripheral disconnected");
                return Err(SplitDriverError::Disconnected);
            }
            error!("BLE message_to_peripheral_write error: {:?}", e);
        }

        Ok(gatt_msg.len)
    }
}

/// Keep one peripheral link's connection parameters in sync with the keyboard's
/// sleep state. Runs for as long as the link is up.
async fn update_conn_params_on_sleep_change<
    'b,
    's: 'b,
    C: Controller + ControllerCmdAsync<LeSetPhy> + ControllerCmdSync<LeReadLocalSupportedFeatures> + RateCmds,
    P: PacketPool,
>(
    stack: &'b Stack<'s, C, P>,
    conn: &Connection<'b, P>,
) -> Result<(), BleHostError<C::Error>> {
    let mut sleep_events = SleepStateEvent::subscriber();

    let mut sleeping = crate::state::current_sleep_state();
    if !sleeping {
        // Restart the idle timeout so service discovery isn't cut short. Asleep
        // this isn't user activity, so discovery runs on the sleep parameters.
        report_activity();
    }

    let mut sleeping_conn_param_applied = false;

    loop {
        if sleeping != sleeping_conn_param_applied && apply_split_rate(stack, conn, sleeping).await {
            sleeping_conn_param_applied = sleeping;
        }

        sleeping = sleep_events.next_event().await.0;
    }
}

#[cfg(all(test, feature = "ext_adv"))]
mod tests {
    use bt_hci::FromHciBytes;
    use bt_hci::param::{BdAddr, LeExtAdvReports};
    use trouble_host::prelude::EventHandler;

    use super::{PERIPHERAL_FOUND, ScanHandler};

    #[cfg(feature = "shorter_conn_interval")]
    #[test]
    fn unsupported_sci_keeps_legacy_split_sleep_and_wake_rates() {
        use bt_hci::cmd::le::{LeConnectionRateRequest, LeCreateConn};
        use bt_hci::param::LeConnRole;
        use embassy_futures::join::join;
        use trouble_host::prelude::{Address, ConnectConfig, DefaultPacketPool, HostResources, ScanConfig};

        use super::{Either, Timer, apply_split_rate, default_split_conn_params, select};
        use crate::ble::fake_hci::FakeController;
        use crate::test_support::{reset_connection_status, test_block_on};

        reset_connection_status();
        crate::ble_stack::rng::seed([7; 32]);
        let mut hci = FakeController::default();
        hci.sci_peer_unsupported = true;
        let peer = [2, 0, 0, 0, 0, 0xc0];
        let mut resources = HostResources::<DefaultPacketPool, 1, 0, 1, 1>::new();
        let stack = trouble_host::new(hci.clone(), &mut resources)
            .set_random_address(Address::random([1, 0, 0, 0, 0, 0xc0]))
            .build();
        let mut runner = stack.runner();
        let check = async {
            let mut central = stack.central();
            let config = ConnectConfig {
                connect_params: default_split_conn_params(),
                scan_config: ScanConfig {
                    filter_accept_list: &[Address::random(peer)],
                    ..Default::default()
                },
            };
            let (conn, ()) = join(central.connect(&config), async {
                while hci.sent::<LeCreateConn>().is_empty() {
                    Timer::after_millis(1).await;
                }
                hci.complete_connection(1, peer, LeConnRole::Central);
            })
            .await;
            let conn = conn.unwrap();

            assert!(apply_split_rate(&stack, &conn, true).await);
            assert!(apply_split_rate(&stack, &conn, false).await);
            assert_eq!(hci.sent::<LeConnectionRateRequest>().len(), 2);

            #[cfg(feature = "subrating")]
            {
                use bt_hci::cmd::le::{LeSubrateRequest, LeSubrateRequestParams};

                let rates: Vec<_> = hci
                    .sent::<LeSubrateRequest>()
                    .iter()
                    .map(|bytes| {
                        let params = LeSubrateRequestParams::from_hci_bytes_complete(bytes).unwrap();
                        (params.subrate_min, params.max_latency)
                    })
                    .collect();
                assert_eq!(rates, [(100, 1), (1, 30)]);
            }
            #[cfg(not(feature = "subrating"))]
            {
                use bt_hci::cmd::le::{LeConnUpdate, LeConnUpdateParams};
                use embassy_time::Duration;

                let rates: Vec<_> = hci
                    .sent::<LeConnUpdate>()
                    .iter()
                    .map(|bytes| {
                        let LeConnUpdateParams {
                            conn_interval_min,
                            max_latency,
                            ..
                        } = LeConnUpdateParams::from_hci_bytes_complete(bytes).unwrap();
                        (
                            Duration::from_micros(u64::from(conn_interval_min.as_u16()) * 1_250),
                            max_latency,
                        )
                    })
                    .collect();
                assert_eq!(
                    rates,
                    [(Duration::from_millis(200), 20), (Duration::from_micros(7_500), 30)]
                );
            }
        };
        assert!(matches!(test_block_on(select(runner.run(), check)), Either::Second(())));
    }

    #[test]
    fn extended_reports_discover_only_split_peripherals() {
        for (data, expected_id) in [
            (&[0x02, 0x01, 0x04, 0x05, 0xFF, 0x53, 0x52, 0x00, 0x02][..], Some(2)),
            (&[0x04, 0xFF, 0x53, 0x52, 0x01][..], None),
            (&[0x05, 0xFF, 0x4C, 0x00, 0x00, 0x02][..], None),
        ] {
            // One legacy ADV_IND carried in an LE Extended Advertising Report.
            let mut bytes = std::vec![
                1, 0x13, 0, 1, 1, 2, 3, 4, 5, 0xC6, 1, 0, 0xFF, 0x7F, 0xC0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ];
            bytes.push(data.len() as u8);
            bytes.extend_from_slice(data);
            let (reports, rest) = LeExtAdvReports::from_hci_bytes(&bytes).unwrap();
            assert!(rest.is_empty());
            PERIPHERAL_FOUND.reset();
            ScanHandler.on_ext_adv_reports(reports.iter());
            assert_eq!(
                PERIPHERAL_FOUND.try_take(),
                expected_id.map(|id| (id, BdAddr::new([1, 2, 3, 4, 5, 0xC6])))
            );
        }
    }
}
