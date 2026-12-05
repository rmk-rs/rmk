use core::pin::{Pin, pin};

#[cfg(feature = "subrating")]
use bt_hci::cmd::le::LeSubrateRequest;
use bt_hci::cmd::le::{LeRand, LeReadLocalSupportedFeatures, LeReadPhy, LeSetPhy};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
#[cfg(feature = "split")]
use embassy_futures::join::join3;
use embassy_futures::join::{join, join5};
use embassy_futures::select::{Either, Either4, select, select_slice, select4};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer};
use heapless::LinearMap;
use rmk_types::ble::BleState;
use rmk_types::connection::ConnectionType;
use trouble_host::prelude::*;
use usbd_hid::descriptor::{MediaKeyboardReport, SystemControlReport};

use crate::ble::battery_service::BleBatteryServer;
use crate::ble::ble_server::{HidConnection, Server};
use crate::ble::gatt::gatt_events_task;
#[cfg(feature = "host")]
use crate::ble::host::{HOST_WRITE_BUFFER_SIZE, HostConnection};
use crate::ble::led::BleLedReader;
#[cfg(not(feature = "split"))]
use crate::ble_stack::NoopHandler;
use crate::ble_stack::adv::{Adv, advertise};
use crate::ble_stack::profile::{ProfileManager, set_stack_bond};
pub use crate::ble_stack::{CentralCmds, ExtAdvCmds};
use crate::ble_stack::{array_from_fn, ble_task, rng, update_ble_phy, update_conn_params};
#[cfg(feature = "dongle")]
use crate::channel::DONGLE_PROFILE;
use crate::channel::{BLE_PROFILE_CHANNEL, BLE_REPORT_CHANNEL, LED_SIGNAL};
use crate::config::{BleBatteryConfig, DeviceConfig, RmkConfig};
use crate::core_traits::Runnable;
use crate::event::{SleepState, SleepStateEvent, SubscribableEvent};
use crate::hid::Report;
use crate::sleep::report_activity;
#[cfg(feature = "split")]
use crate::split::PeripheralMatrixConfig;
#[cfg(feature = "split")]
use crate::split::ble::central::{run_peripheral_sessions, scan_and_connect_peripherals};
use crate::state::{
    NotReadyForSystemOff, current_sleep_state, run_led_reader, set_ble_state, wait_for_connection_status,
};
use crate::{TOTAL_BLE_PROFILES, poll_separately};

mod battery_service;
pub(crate) mod ble_server;
mod device_info;
#[cfg(feature = "dongle")]
mod dongle_event;
#[cfg(test)]
mod fake_hci;
mod gatt;
#[cfg(feature = "host")]
pub(crate) mod host;
pub(crate) mod led;
pub mod passkey;

#[cfg(all(feature = "subrating", feature = "_no_subrating"))]
compile_error!("You may not enable feature `subrating` on unsupported platforms!");

#[cfg(all(feature = "pico_w_ble", feature = "ext_adv"))]
compile_error!("Pico W does not support extended HCI advertising commands");

/// Simultaneous host and dongle connections, set by `[ble] max_connections`.
#[doc(hidden)]
pub const NUM_HOST_LINKS: usize = crate::NUM_HOST_LINKS;

/// Max number of connections of a keyboard's BLE stack; a dongle sizes its
/// own — see [`crate::dongle::Dongle`].
#[doc(hidden)]
pub const CONNECTIONS_MAX: usize = crate::NUM_SPLIT_PERIPHERALS + NUM_HOST_LINKS;
// Fixed ATT/SMP/signalling channels do not consume dynamic L2CAP slots.
const L2CAP_CHANNELS_MAX: usize = 0;
// Custom messages share the GATT write dispatcher with the host protocol.
const GATT_WRITE_BUFFER_SIZE: usize = {
    #[cfg(feature = "host")]
    let size = HOST_WRITE_BUFFER_SIZE;
    #[cfg(not(feature = "host"))]
    let size = 32;
    #[cfg(all(feature = "dongle", feature = "custom_message"))]
    let size = {
        let custom =
            <crate::custom_message::CustomMessage as postcard::experimental::max_size::MaxSize>::POSTCARD_MAX_SIZE;
        if custom > size { custom } else { size }
    };
    size
};
/// Default SDC Link Layer TX/RX packet size, in bytes.
pub const SDC_PACKET_SIZE: usize = 251;
/// Default number of SDC TX packet buffers per connection.
pub const SDC_TX_BUFFERS: u8 = 3;
/// Default number of SDC RX packet buffers per connection.
pub const SDC_RX_BUFFERS: u8 = 3;

/// Calculate ESP BLE controller capacity for central and peripheral links.
#[doc(hidden)]
#[cfg(feature = "_esp_ble")]
pub const fn calculate_esp_ble_capacity(central_links: usize, peripheral_links: usize) -> u8 {
    let mut capacity = central_links + peripheral_links;
    let limit = if cfg!(any(feature = "esp32c3_ble", feature = "esp32s3_ble")) {
        // C3/S3 share activity slots between connections, scanning, and advertising.
        capacity += (central_links > 0) as usize + (peripheral_links > 0) as usize;
        10
    } else if cfg!(feature = "esp32s31_ble") {
        10
    } else if cfg!(feature = "esp32h2_ble") {
        35
    } else {
        70
    };
    assert!(
        capacity > 0 && capacity <= limit,
        "BLE controller capacity is outside the chip's limits"
    );
    capacity as u8
}

/// Calculate SDC memory using the same packet size and buffer counts as the controller.
#[doc(hidden)]
pub const fn calculate_sdc_memory_size(
    central_links: usize,
    peripheral_links: usize,
    packet_size: usize,
    tx_buffers: u8,
    rx_buffers: u8,
) -> usize {
    // SDC_MEM_PER_{CENTRAL,PERIPHERAL}_LINK plus their shared-memory bounds.
    let buffers = (tx_buffers as usize + rx_buffers as usize) * (packet_size + 15) - 84;
    let links = central_links * (803 + buffers + 21) + peripheral_links * (923 + buffers + 17);
    let advertising = (5184 + 31 * 18) / 10; // SDC_MEM_PER_ADV_SET(31).
    // SDC_MEM_SCAN[_EXT](3); scanning and initiating run sequentially.
    let scanning = if central_links > 0 {
        408 + 3 * if cfg!(feature = "ext_adv") { 320 } else { 104 }
    } else {
        0
    };
    let subrating = if cfg!(feature = "subrating") {
        12 + (central_links + peripheral_links) * 60
    } else {
        0
    };
    let filter_accept_list = 4 + 8 * 8; // SDC_MEM_FAL(8).
    (links + advertising + scanning + subrating + filter_accept_list + 7) & !7
}

// Not inlined, so `trouble_host::new`'s by-value temporaries leave the stack before the BLE tasks are polled.
// TODO: Remove this after `trouble_host` makes `new` never inlined.
#[inline(never)]
fn build_ble_stack<'a, C: Controller>(
    controller: C,
    resources: &'a mut HostResources<DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX, 1, TOTAL_BLE_PROFILES>,
    address: [u8; 6],
) -> Stack<'a, C, DefaultPacketPool> {
    trouble_host::new(controller, resources)
        .set_random_address(Address::random(address))
        .build()
}

/// BLE transport. Owns the whole BLE stack.
///
/// On a split build the transport is the BLE split central:
/// `run` also loads the peripherals' stored addresses and drives the
/// radio and per-peripheral session tasks on the same stack.
pub struct BleTransport<'a, C>
where
    C: Controller + ControllerCmdAsync<LeSetPhy> + ControllerCmdSync<LeReadLocalSupportedFeatures>,
{
    /// Taken by `run`: the stack it builds consumes the controller.
    /// The option can be removed by changing to `run(self)`, but it requires
    /// https://github.com/rust-lang/rust/issues/59087 to be fixed
    controller: Option<C>,
    address: [u8; 6],
    device_config: DeviceConfig<'static>,
    battery_config: BleBatteryConfig,
    /// One matrix region per split peripheral.
    #[cfg(feature = "split")]
    peripheral_matrices: [PeripheralMatrixConfig; crate::NUM_SPLIT_PERIPHERALS],
    #[cfg(feature = "host")]
    host_service: Option<&'a crate::host::HostService<'a>>,
    // Keeps `'a` in the type's parameter list across all feature configurations.
    #[cfg(not(feature = "host"))]
    _phantom: core::marker::PhantomData<&'a ()>,
}

impl<'a, C> BleTransport<'a, C>
where
    C: Controller + ControllerCmdAsync<LeSetPhy> + ControllerCmdSync<LeReadLocalSupportedFeatures>,
{
    pub fn new(
        controller: C,
        address: [u8; 6],
        rmk_config: RmkConfig<'static>,
        #[cfg(feature = "split")] peripheral_matrices: [PeripheralMatrixConfig; crate::NUM_SPLIT_PERIPHERALS],
    ) -> Self {
        Self {
            controller: Some(controller),
            address,
            device_config: rmk_config.device_config,
            battery_config: rmk_config.ble_battery_config,
            #[cfg(feature = "split")]
            peripheral_matrices,
            #[cfg(feature = "host")]
            host_service: None,
            #[cfg(not(feature = "host"))]
            _phantom: core::marker::PhantomData,
        }
    }

    /// Attach the host-protocol service (Vial or Rynk, picked at compile
    /// time by feature). See
    /// [`UsbTransport::with_host_service`](crate::usb::UsbTransport::with_host_service).
    #[cfg(feature = "host")]
    pub fn with_host_service(mut self, service: &'a crate::host::HostService<'a>) -> Self {
        self.host_service = Some(service);
        self
    }
}

impl<
    'a,
    #[cfg(not(feature = "split"))] C,
    #[cfg(all(feature = "split", not(feature = "subrating")))] C: CentralCmds,
    #[cfg(feature = "subrating")] C: CentralCmds + ControllerCmdAsync<LeSubrateRequest>,
> Runnable for BleTransport<'a, C>
where
    C: Controller
        + ExtAdvCmds
        + ControllerCmdAsync<LeSetPhy>
        + ControllerCmdSync<LeReadPhy>
        + ControllerCmdSync<LeReadLocalSupportedFeatures>
        + ControllerCmdSync<LeRand>,
{
    async fn run(&mut self) -> ! {
        let controller = self.controller.take().expect("BleTransport::run called twice");
        rng::init(&controller).await;

        let mut resources = HostResources::new();
        let stack = build_ble_stack(controller, &mut resources, self.address);
        let keyboard = pin!(run_ble_keyboard(
            &stack,
            self.address,
            &self.device_config,
            &self.battery_config,
            #[cfg(feature = "host")]
            self.host_service,
        ));

        #[cfg(not(feature = "split"))]
        {
            keyboard.await
        }
        #[cfg(feature = "split")]
        {
            // Sessions receive a connection per slot and send the slot ID back for reconnection.
            let conn_channels = core::array::from_fn(|_| Channel::new());
            let ended = Channel::new();
            let sessions = pin!(run_peripheral_sessions(
                &conn_channels,
                &ended,
                &stack,
                &self.peripheral_matrices
            ));

            join3(
                poll_separately(keyboard),
                poll_separately(sessions),
                scan_and_connect_peripherals(&stack, &conn_channels, &ended),
            )
            .await;
            unreachable!("BleTransport sub-tasks must run forever")
        }
    }
}

/// Restore the persisted preferred connection at startup, falling back to `Ble`
/// when USB is disabled or `Usb` otherwise.
async fn restore_preferred_connection() {
    if let Ok(Some(crate::storage::schema::StorageValue::ConnectionType(c))) =
        crate::storage::read(crate::storage::schema::StorageKey::ConnectionType).await
    {
        crate::state::set_preferred_connection(c);
        return;
    }
    let default = if cfg!(feature = "_no_usb") {
        ConnectionType::Ble
    } else {
        ConnectionType::Usb
    };
    crate::state::set_preferred_connection(default);
}

/// Owns the GATT server and the profile manager, and advertises→connects→
/// serves forever alongside the stack runner.
async fn run_ble_keyboard<
    #[cfg(feature = "host")] 'r,
    C: Controller
        + ExtAdvCmds
        + ControllerCmdAsync<LeSetPhy>
        + ControllerCmdSync<LeReadPhy>
        + ControllerCmdSync<LeReadLocalSupportedFeatures>,
>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    address: [u8; 6],
    device_config: &DeviceConfig<'static>,
    battery_config: &BleBatteryConfig,
    #[cfg(feature = "host")] host_service: Option<&'r crate::host::HostService<'r>>,
) -> ! {
    let product_name = device_config.product_name;

    info!("Starting advertising and GATT service");
    let Ok(server) = &Server::new_keyboard(product_name) else {
        panic!("product name is too long for BLE");
    };
    server.configure(device_config);

    if crate::ble::passkey::passkey_entry_enabled() {
        stack.set_io_capabilities(IoCapabilities::KeyboardOnly);
    }

    // Restore the persisted state from storage
    restore_preferred_connection().await;
    let profile_manager: ProfileManager<TOTAL_BLE_PROFILES> = ProfileManager::new().await;

    let mut peripheral = stack.peripheral();
    let runner = stack.runner();

    // When a connection is ended, the worker sends `completed` signal to `connection_loop` where the u8 indicates the profile number,
    // then `connection_loop` determines whether to start advertising again.
    // Each link carries its guard, so it holds the chip on until its worker has ended it.
    let accepted_connections: Channel<
        NoopRawMutex,
        (GattConnection<'_, '_, DefaultPacketPool>, u8, NotReadyForSystemOff),
        1,
    > = Channel::new();
    let completed: Channel<NoopRawMutex, u8, NUM_HOST_LINKS> = Channel::new();
    let mut workers = array_from_fn::<_, NUM_HOST_LINKS>(|_| async {
        loop {
            let (conn, profile_id, _not_ready) = accepted_connections.receive().await;
            let session = serve_keyboard_connection(
                server,
                &conn,
                stack,
                profile_id,
                &profile_manager,
                battery_config,
                #[cfg(feature = "host")]
                host_service,
            );
            poll_separately(pin!(session)).await;
            drop(conn);
            completed.send(profile_id).await;
        }
    });
    // Pinned in place: `pin!` would build the array in a poll-frame temporary and copy it.
    // SAFETY: shadowed, so the array is never moved again.
    let workers = unsafe { Pin::new_unchecked(&mut workers) };

    // The connection loop advertises and connects to a host, then handles the connection to workers via `accepted_connections` channel.
    let connection_loop = async {
        // Keep host and dongle handles until their GATT workers finish.
        let mut host_connections = LinearMap::<u8, Connection<'_, DefaultPacketPool>, NUM_HOST_LINKS>::new();
        // How long a profile keeps advertising before it sleeps, and how much of
        // that is fast when a host should connect soon: a bonded host reconnecting,
        // or a new host pairing with a profile that waits for one.
        const ADV_PERIOD: Duration = Duration::from_secs(300);
        const FAST_ADV: Duration = Duration::from_secs(30);
        // Start of the current advertising period; `None` while asleep until input.
        let mut adv_start = Some(Instant::now());
        // Let USB detection run before the first advertisement.
        Timer::after_millis(10).await;
        let mut sleep_events = SleepStateEvent::subscriber();

        loop {
            if current_sleep_state().is_off() {
                profile_manager.set_pairing(None);
                set_ble_state(crate::state::current_profile(), BleState::Inactive);
                for conn in host_connections.values() {
                    conn.disconnect();
                }
                // A link ends when its worker does, which may be after Off: a
                // link still up on wake ends through `completed` below.
                while let Either::Second(ended) =
                    select(sleep_events.get_and(|e| !e.is_off()), completed.receive()).await
                {
                    host_connections.remove(&ended);
                    set_ble_state(ended, BleState::Inactive);
                }
                adv_start = Some(Instant::now());
                continue;
            }

            let profile_id = crate::state::current_profile();
            let name = server.profile_name(profile_id);
            let local_address = cfg!(feature = "ext_adv")
                .then(|| BdAddr::new(crate::ble_stack::profile::profile_address(address, profile_id)));
            let bond = profile_manager.bond_info(profile_id);

            let advertise_and_connect = async {
                // Advertise only while this profile has no link and a worker is free.
                if host_connections.contains_key(&profile_id) || host_connections.len() == NUM_HOST_LINKS {
                    return core::future::pending().await;
                }

                let Some(start) = adv_start else {
                    return core::future::pending().await;
                };

                let fast_until = start + FAST_ADV;
                let adv = match &bond {
                    #[cfg(feature = "dongle")]
                    Some(bond) if profile_id == DONGLE_PROFILE => Adv::Directed(bond.info.identity.addr),
                    #[cfg(feature = "dongle")]
                    None if profile_id == DONGLE_PROFILE => Adv::DongleSeeking,
                    bond => Adv::Host {
                        name: name.first().map_or(product_name, |name| name.as_str()),
                        fast: (bond.is_some() || profile_manager.is_pairing(profile_id)) && Instant::now() < fast_until,
                    },
                };
                // Fast advertising stops early, so it restarts at the slow interval.
                let stop = match adv {
                    Adv::Host { fast: true, .. } => fast_until,
                    _ => start + ADV_PERIOD,
                };
                set_stack_bond(stack, bond.as_ref().map(|bond| bond.info.clone()));
                set_ble_state(profile_id, BleState::Advertising);
                advertise(
                    &mut peripheral,
                    &server.server,
                    adv,
                    local_address,
                    stop.saturating_duration_since(Instant::now()),
                )
                .await
            };

            // Off tears the links down; Active brings advertising back after it timed out.
            let sleep_wake = sleep_events.get_and(|e| e.is_off() || (adv_start.is_none() && e.0 == SleepState::Active));

            let gatt_conn = match select4(
                advertise_and_connect,
                BLE_PROFILE_CHANNEL.receive(),
                completed.receive(),
                sleep_wake,
            )
            .await
            {
                Either4::First(Ok(gatt_conn)) => gatt_conn,
                // Only fast advertising ended; the advertising period continues.
                Either4::First(Err(BleHostError::BleHost(Error::Timeout)))
                    if adv_start.is_some_and(|start| Instant::now() < start + ADV_PERIOD) =>
                {
                    continue;
                }
                Either4::First(Err(BleHostError::BleHost(Error::Timeout))) => {
                    profile_manager.set_pairing(None);
                    adv_start = None;
                    set_ble_state(profile_id, BleState::Inactive);
                    continue;
                }
                Either4::First(Err(e)) => {
                    set_ble_state(profile_id, BleState::Inactive);
                    error!("Advertise error: {:?}", e);
                    Timer::after_millis(200).await;
                    continue;
                }
                Either4::Second(action) => {
                    use crate::channel::BleProfileAction::{ClearBond, Disconnect, Next, Previous, Switch};

                    let last_host = crate::NUM_BLE_PROFILES.saturating_sub(1) as u8;
                    let target = match action {
                        Switch(target) | Disconnect(target) => target,
                        ClearBond(target) => target.unwrap_or(profile_id),
                        Next if profile_id < last_host => profile_id + 1,
                        Next => 0,
                        Previous => profile_id.checked_sub(1).unwrap_or(last_host),
                    };
                    if matches!(action, Disconnect(_) | ClearBond(_)) {
                        if target == profile_id {
                            // The selected profile waits for a new host.
                            profile_manager.set_pairing(Some(target));
                            set_ble_state(target, BleState::Inactive);
                            report_activity();
                            adv_start = Some(Instant::now());
                        }
                        if let Some(conn) = host_connections.get(&target) {
                            conn.disconnect();
                        }
                        if matches!(action, ClearBond(_)) {
                            profile_manager.clear_bond(target);
                        }
                        continue;
                    }
                    if target == profile_id {
                        // Selecting the profile again brings back the bond that re-pairing hid.
                        profile_manager.set_pairing(None);
                        continue;
                    }
                    // End re-pairing before a switch leaves this profile's status behind.
                    profile_manager.set_pairing(None);
                    report_activity();
                    adv_start = Some(Instant::now());
                    // Keep a paired link unless the target profile needs its slot.
                    let keep_connected = (host_connections.contains_key(&target)
                        || host_connections.len() < NUM_HOST_LINKS)
                        && host_connections.get(&profile_id).is_some_and(|conn| {
                            conn.security_level().is_ok_and(|level| level.encrypted())
                                && profile_manager
                                    .bond_info(profile_id)
                                    .is_some_and(|bond| bond.info.identity.match_identity(&conn.peer_identity()))
                        });
                    if !keep_connected {
                        set_ble_state(profile_id, BleState::Inactive);
                        if let Some(conn) = host_connections.get(&profile_id) {
                            conn.disconnect();
                        }
                    }
                    profile_manager.switch_profile(target);
                    continue;
                }
                Either4::Third(ended) => {
                    host_connections.remove(&ended);
                    if ended == profile_id && crate::state::current_ble_status().state == BleState::Connected {
                        adv_start = Some(Instant::now());
                    }
                    set_ble_state(ended, BleState::Inactive);
                    continue;
                }
                Either4::Fourth(e) => {
                    if adv_start.is_none() && e.0 == SleepState::Active {
                        adv_start = Some(Instant::now());
                    }
                    continue;
                }
            };

            let conn = gatt_conn.raw();
            let peer = conn.peer_identity();
            let own_host = bond
                .as_ref()
                .is_some_and(|bond| bond.info.identity.match_identity(&peer));
            // A replaced advertisement can still deliver a late connection.
            #[cfg(feature = "ext_adv")]
            if conn.local_address() != local_address {
                warn!("[ble] late connection belongs to another profile");
                disconnect(&gatt_conn).await;
                continue;
            }
            #[cfg(feature = "dongle")]
            if profile_id == DONGLE_PROFILE && bond.is_some() && !own_host {
                warn!("[ble] peer does not match its dongle profile");
                disconnect(&gatt_conn).await;
                continue;
            }
            // Without `ext_adv` every profile shares one address, so a host bonded to another
            // profile reconnects here on its own.
            #[cfg(not(feature = "ext_adv"))]
            if !own_host && profile_manager.is_bonded(&peer) {
                warn!("[ble] peer is bonded to another profile");
                disconnect(&gatt_conn).await;
                continue;
            }
            if let Err(e) = conn.set_bondable(true) {
                error!("Set bondable error: {:?}", e);
                continue;
            }
            if let Some(bond) = bond {
                if own_host {
                    match ClientAttTableView::try_from_raw(&bond.cccd_table) {
                        Ok(view) => server.set_client_att_table(conn, &view),
                        Err(e) => warn!("Invalid stored CCCD table: {:?}", e),
                    }
                } else if let Err(e) = stack.remove_bond_information(bond.info.identity) {
                    warn!("Remove previous peer from BLE stack: {:?}", e);
                }
            }
            let _ = host_connections.insert(profile_id, conn.clone());
            accepted_connections
                .send((gatt_conn, profile_id, NotReadyForSystemOff::acquire()))
                .await;
        }
    };

    #[cfg(feature = "split")]
    let event_handler = crate::split::ble::central::ScanHandler;
    #[cfg(not(feature = "split"))]
    let event_handler = NoopHandler;

    let mut ble_led_reader = BleLedReader;
    join5(
        ble_task(runner, &event_handler),
        connection_loop,
        // Apply pending measurements before workers answer GATT requests in the same poll.
        select(server.batteries.update_values(server.table()), select_slice(workers)),
        run_led_reader(&mut ble_led_reader, ConnectionType::Ble),
        profile_manager.run(),
    )
    .await;
    unreachable!("BleTransport sub-tasks must run forever")
}

/// Drop the link and wait for it to actually go down.
async fn disconnect(conn: &GattConnection<'_, '_, DefaultPacketPool>) {
    if !conn.raw().is_connected() {
        return;
    }
    conn.raw().disconnect();
    while !matches!(conn.next().await, GattConnectionEvent::Disconnected { .. }) {}
}

/// Set keyboard <-> host connection parameters
async fn set_conn_params(
    stack: &Stack<'_, impl Controller + ControllerCmdSync<LeReadLocalSupportedFeatures>, DefaultPacketPool>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
) {
    let requests = [
        // The first request is what Apple devices accept:
        // https://developer.apple.com/accessories/Accessory-Design-Guidelines.pdf
        (Duration::from_millis(15), 30, Duration::from_secs(6)),
        // The second request is for best performance
        (Duration::from_micros(7500), 60, Duration::from_secs(6)),
    ];

    for (interval, max_latency, supervision_timeout) in requests {
        // Wait 5 seconds before each request to avoid connection drop
        embassy_time::Timer::after_secs(5).await;

        update_conn_params(
            stack,
            conn.raw(),
            &RequestedConnParams {
                min_connection_interval: interval,
                max_connection_interval: interval,
                max_latency,
                supervision_timeout,
                ..Default::default()
            },
        )
        .await;
    }
}

/// Serve one host connection until its GATT Disconnected event.
async fn serve_keyboard_connection<
    C: Controller
        + ControllerCmdAsync<LeSetPhy>
        + ControllerCmdSync<LeReadPhy>
        + ControllerCmdSync<LeReadLocalSupportedFeatures>,
>(
    server: &Server<'_>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    stack: &Stack<'_, C, DefaultPacketPool>,
    profile_id: u8,
    profile_manager: &ProfileManager<TOTAL_BLE_PROFILES>,
    battery_config: &BleBatteryConfig,
    #[cfg(feature = "host")] host_service: Option<&crate::host::HostService<'_>>,
) {
    let hid = &HidConnection {
        service: &server.hid_service,
        conn,
        leds: Default::default(),
    };
    let mut ble_battery_server = battery_config.enabled.then(|| BleBatteryServer::new(server, conn));

    // `use_1m_phy` exists for legacy host adapters that cannot do 2M.
    // Always use 2M for the dongle link.
    #[cfg(feature = "dongle")]
    let dongle_link = profile_id == crate::channel::DONGLE_PROFILE;
    #[cfg(not(feature = "dongle"))]
    let dongle_link = false;
    let host_phy = if !dongle_link && (!crate::BLE_USE_2M_PHY || cfg!(feature = "use_1m_phy")) {
        PhyKind::Le1M
    } else {
        PhyKind::Le2M
    };
    #[cfg(not(feature = "split"))]
    let battery_task = ble_battery_server.run();
    #[cfg(feature = "split")]
    let battery_task = join(ble_battery_server.run(), server.batteries.notify_peripherals(conn));

    // A PHY request sent while the link is still being set up races the controller's own
    // link-layer setup, so wait until the connection reports itself ready.
    let phy_task = async {
        wait_for_connection_status(|s| s.ble[profile_id as usize].state == BleState::Connected).await;
        update_ble_phy(stack, conn.raw(), host_phy).await;
    };

    let writer_task = async {
        loop {
            wait_for_connection_status(|s| s.selected == profile_id).await;
            // The host sends lock LEDs only when they change. Restore its state on selection.
            LED_SIGNAL.signal(hid.leds.get());
            // One wait spans every report of this selection, so a report costs no subscriber.
            let mut deselected = pin!(wait_for_connection_status(|s| s.selected != profile_id));
            while let Either::Second(report) = select(deselected.as_mut(), BLE_REPORT_CHANNEL.receive()).await {
                if let Err(e) = hid.write_report(&report).await {
                    error!("Failed to send report: {:?}", e);
                }
            }
            for report in [
                Report::KeyboardReport(Default::default()),
                Report::MouseReport(Default::default()),
                Report::MediaKeyboardReport(MediaKeyboardReport { usage_id: 0 }),
                Report::SystemControlReport(SystemControlReport { usage_id: 0 }),
                #[cfg(feature = "steno")]
                Report::StenoReport(Default::default()),
            ] {
                let _ = hid.write_report(&report).await;
            }
        }
    };

    #[cfg(feature = "host")]
    let protocol = host_service.map(|service| (HostConnection::new(server), service));
    let host_sessions = async {
        #[cfg(feature = "host")]
        if let Some((host, service)) = &protocol {
            // A session-fatal TX error restarts the protocol on the same connection.
            loop {
                host.run(conn, service).await;
            }
        }
    };
    let dongle_events = async {
        #[cfg(feature = "dongle")]
        if dongle_link {
            crate::ble::dongle_event::run(server, conn).await;
        }
    };

    select(
        gatt_events_task(
            server,
            hid,
            profile_id,
            profile_manager,
            #[cfg(feature = "host")]
            protocol.as_ref().map(|(host, _)| host),
        ),
        join5(
            host_sessions,
            set_conn_params(stack, conn),
            join(phy_task, battery_task),
            writer_task,
            dongle_events,
        ),
    )
    .await;
}

#[cfg(test)]
mod tests;
