#[cfg(feature = "subrating")]
use bt_hci::{cmd::le::LeSetHostFeature, controller::ControllerCmdSync};
use embassy_futures::join::join;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Timer, with_timeout};
#[cfg(feature = "custom_message")]
use postcard::experimental::max_size::MaxSize;
use rmk_types::connection::ConnectionStatus;
use trouble_host::prelude::*;

use super::{GattSplitMessage, SplitMessage};
use crate::ble_stack::ExtAdvCmds;
use crate::ble_stack::adv::{Adv, advertise};
#[cfg(feature = "custom_message")]
use crate::custom_message::{CustomMessage, CustomMessageTarget, forward};
use crate::event::{CentralConnectedEvent, SleepState, SleepStateEvent, SubscribableEvent, publish_event};
use crate::split::driver::{SplitDriverError, SplitReader, SplitWriter};
use crate::split::peripheral::SplitPeripheral;
use crate::state::{NotReadyForSystemOff, current_sleep_state, update_status};
#[cfg(feature = "storage")]
use crate::storage::schema::PeerAddress;

/// Gatt service used in split peripheral to send split message to central
#[gatt_service(uuid = "4dd5fbaa-18e5-4b07-bf0a-353698659946")]
pub(crate) struct SplitBleService {
    #[characteristic(uuid = "0e6313e3-bd0b-45c2-8d2e-37a2e8128bc3", read, notify, indicate)]
    pub(crate) message_to_central: GattSplitMessage,

    #[characteristic(uuid = "4b3514fb-cae4-4d38-a097-3a2a3d1c3b9c", write_without_response, read, notify)]
    pub(crate) message_to_peripheral: GattSplitMessage,

    #[cfg(feature = "custom_message")]
    #[characteristic(uuid = "5f2a7c14-9b3e-4a51-8d76-2c1e4b8a6f03", read, notify)]
    pub(crate) custom_to_central: heapless::Vec<u8, { crate::custom_message::CustomMessage::POSTCARD_MAX_SIZE }>,
    #[cfg(feature = "custom_message")]
    #[characteristic(uuid = "5f2a7c15-9b3e-4a51-8d76-2c1e4b8a6f03", write_without_response, read)]
    pub(crate) custom_to_peripheral: heapless::Vec<u8, { crate::custom_message::CustomMessage::POSTCARD_MAX_SIZE }>,
}

/// Gatt server in split peripheral
#[gatt_server]
pub(crate) struct BleSplitPeripheralServer {
    pub(crate) service: SplitBleService,
}

/// BLE driver for split peripheral
pub(crate) struct BleSplitPeripheralDriver<'stack, 'server, 'c, P: PacketPool> {
    message_to_peripheral: Characteristic<GattSplitMessage>,
    message_to_central: Characteristic<GattSplitMessage>,
    #[cfg(feature = "custom_message")]
    custom_to_peripheral:
        Characteristic<heapless::Vec<u8, { crate::custom_message::CustomMessage::POSTCARD_MAX_SIZE }>>,
    conn: &'c GattConnection<'stack, 'server, P>,
}

impl<'stack, 'server, 'c, P: PacketPool> BleSplitPeripheralDriver<'stack, 'server, 'c, P> {
    pub(crate) fn new(server: &'server BleSplitPeripheralServer, conn: &'c GattConnection<'stack, 'server, P>) -> Self {
        Self {
            message_to_central: server.service.message_to_central.clone(),
            message_to_peripheral: server.service.message_to_peripheral.clone(),
            #[cfg(feature = "custom_message")]
            custom_to_peripheral: server.service.custom_to_peripheral.clone(),
            conn,
        }
    }
}

impl<'stack, 'server, 'c, P: PacketPool> SplitReader for BleSplitPeripheralDriver<'stack, 'server, 'c, P> {
    async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
        let message = loop {
            match self.conn.next().await {
                GattConnectionEvent::Disconnected { reason } => {
                    error!("Disconnected from central: {:?}", reason);
                    update_status(|c| *c = ConnectionStatus::new());
                    return Err(SplitDriverError::Disconnected);
                }
                GattConnectionEvent::Gatt { event: gatt_event } => {
                    match &gatt_event {
                        GattEvent::Read(event) => {
                            info!("Gatt read event: {:?}", event.handle());
                        }
                        GattEvent::Write(event) => {
                            // Write to peripheral
                            if event.handle() == self.message_to_peripheral.handle {
                                let parsed = event.with_data(|_, data| {
                                    trace!("Got message from central: {:?}", data);
                                    postcard::from_bytes::<SplitMessage>(data)
                                });
                                match parsed {
                                    Ok(message) => {
                                        trace!("Message from central: {:?}", message);
                                        break message;
                                    }
                                    Err(e) => error!("Postcard deserialize split message error: {}", e),
                                }
                            } else if cfg!(feature = "custom_message") && {
                                #[cfg(feature = "custom_message")]
                                {
                                    event.handle() == self.custom_to_peripheral.handle
                                }
                                #[cfg(not(feature = "custom_message"))]
                                {
                                    false
                                }
                            } {
                                // Not a `SplitMessage`, so the read goes on.
                                // A peripheral has nowhere to forward to.
                                #[cfg(feature = "custom_message")]
                                event.with_data(|_, data| match postcard::from_bytes::<CustomMessage>(data) {
                                    // An end of the chain: it delivers what names it and
                                    // has nowhere to relay the rest to.
                                    Ok(message) => {
                                        if message.target == CustomMessageTarget::Peripherals {
                                            publish_event(message);
                                        }
                                    }
                                    Err(_) => warn!("[split] undecodable custom message dropped"),
                                });
                            } else {
                                info!("Gatt write other event: {:?}", event.handle());
                            }
                        }
                        _ => debug!("Other gatt event"),
                    };
                    match gatt_event.accept() {
                        Ok(r) => r.send().await,
                        Err(e) => warn!("[gatt] error sending response: {:?}", e),
                    }
                }
                GattConnectionEvent::ConnectionParamsUpdated {
                    conn_interval,
                    peripheral_latency,
                    supervision_timeout,
                } => info!(
                    "[split] params updated: interval {:?}us, latency {:?}, timeout {:?}ms",
                    conn_interval.as_micros(),
                    peripheral_latency,
                    supervision_timeout.as_millis()
                ),
                GattConnectionEvent::SubratingParamsUpdated {
                    subrate_factor,
                    peripheral_latency,
                    continuation_number,
                    supervision_timeout,
                } => info!(
                    "[split] subrating updated: subrate {:?}, latency {:?}, continuation {:?}, timeout {:?}ms",
                    subrate_factor,
                    peripheral_latency,
                    continuation_number,
                    supervision_timeout.as_millis()
                ),
                GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
                    info!("[split] PHY updated: {:?}, {:?}", tx_phy, rx_phy)
                }
                _ => (),
            }
        };
        Ok(message)
    }
}

impl<'stack, 'server, 'c, P: PacketPool> SplitWriter for BleSplitPeripheralDriver<'stack, 'server, 'c, P> {
    async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
        let gatt_msg = GattSplitMessage::try_from(message)?;
        debug!("Writing split message to central: {:?}", message);
        self.message_to_central
            .notify(self.conn, &gatt_msg, true)
            .await
            .map_err(|e| {
                error!("BLE notify error: {:?}", e);
                SplitDriverError::BleError(1)
            })?;
        Ok(gatt_msg.len)
    }
}

/// Let the controller accept the central's subrate requests on the split link.
///
/// Must run concurrently with `ble_task()` (whose runner serves the HCI command)
/// and before any advertising, since the flag only applies to links opened after
/// it is set.
#[cfg(feature = "subrating")]
async fn init_subrating_host_feature<C: Controller + ControllerCmdSync<LeSetHostFeature>>(
    stack: &Stack<'_, C, impl PacketPool>,
) {
    let cmd = LeSetHostFeature::new(bt_hci::param::LeHostFeature::CONN_SUBRATING, true);
    if let Err(e) = stack.command(cmd).await {
        error!("[split_peri] error setting subrating host feature flag: {:?}", e);
    }
}

/// Initialize and run the nRF peripheral keyboard service via BLE.
///
/// # Arguments
///
/// * `id` - The id of the peripheral
/// * `central_addr` - The address of the central
/// * `stack` - The stack to use
pub async fn initialize_nrf_ble_split_peripheral_and_run<
    'b,
    's: 'b,
    #[cfg(feature = "subrating")] C: Controller + ExtAdvCmds + ControllerCmdSync<LeSetHostFeature>,
    #[cfg(not(feature = "subrating"))] C: Controller + ExtAdvCmds,
>(
    id: usize,
    stack: &'b Stack<'s, C, DefaultPacketPool>,
) {
    publish_event(CentralConnectedEvent { connected: false });

    let mut peripheral = stack.peripheral();
    let runner = stack.runner();

    // First, read central address from storage
    let mut central_addr = match crate::storage::read(crate::storage::schema::StorageKey::PeerAddress(0)).await {
        Ok(Some(crate::storage::schema::StorageValue::PeerAddress(a))) if a.is_valid => Some(a.address),
        _ => None,
    };

    let peri_task = async {
        // Set subrating host support before any advertising/connecting
        #[cfg(feature = "subrating")]
        init_subrating_host_feature(stack).await;

        let server = BleSplitPeripheralServer::new_default("rmk").unwrap();
        let mut sleep_events = SleepStateEvent::subscriber();
        loop {
            update_status(|c| *c = ConnectionStatus::new());
            publish_event(CentralConnectedEvent { connected: false });
            let seek_timeout = if current_sleep_state().is_off() {
                sleep_events.get_and(|e| !e.is_off()).await;
                // The central may still be Off: seek it only briefly.
                Duration::from_secs(30)
            } else {
                Duration::from_secs(300)
            };
            match select(
                split_peripheral_advertise(id, central_addr, &mut peripheral, &server, seek_timeout),
                sleep_events.get_and(|e| e.is_off()),
            )
            .await
            {
                Either::First(Ok(conn)) => {
                    // Held until the link is down.
                    let _not_ready = NotReadyForSystemOff::acquire();
                    info!("Connected to the central");
                    publish_event(CentralConnectedEvent { connected: true });
                    let new_addr = conn.raw().peer_address().addr.into_inner();
                    if central_addr != Some(new_addr) {
                        info!("Saving central address to storage");
                        // RAM only follows flash here: a peer we cannot persist must be
                        // rediscovered after a reboot rather than silently trusted.
                        if crate::storage::store(crate::storage::schema::StorageItem::PeerAddress(PeerAddress::new(
                            0, true, new_addr,
                        )))
                        .await
                        .is_ok()
                        {
                            central_addr = Some(new_addr);
                        }
                    }
                    let mut split_peripheral = SplitPeripheral::new(BleSplitPeripheralDriver::new(&server, &conn));
                    let link = async {
                        #[cfg(not(feature = "custom_message"))]
                        split_peripheral.run().await;
                        #[cfg(feature = "custom_message")]
                        select(split_peripheral.run(), {
                            // A peripheral has one link, so everything queued goes out on it.
                            let custom_to_central = &server.service.custom_to_central;
                            forward(None, async |encoded| {
                                custom_to_central.notify_raw(&conn, encoded, false).await
                            })
                        })
                        .await;
                    };
                    if let Either::Second(_) = select(link, sleep_events.get_and(|e| e.is_off())).await {
                        conn.raw().disconnect();
                        let _ = with_timeout(Duration::from_secs(2), async {
                            while !matches!(conn.next().await, GattConnectionEvent::Disconnected { .. }) {}
                        })
                        .await;
                    }
                    info!("Disconnected from the central");
                }
                Either::First(Err(BleHostError::BleHost(Error::Timeout))) => {
                    // Timeout: wait for activity on this half, or for Off, which
                    // the top of the loop handles.
                    error!("Connect to central timeout");
                    sleep_events
                        .get_and(|e| matches!(e.0, SleepState::Active | SleepState::Off))
                        .await;
                    continue;
                }
                Either::First(Err(e)) => {
                    error!("Advertise error: {:?}", e);
                    Timer::after_millis(500).await;
                    continue;
                }
                Either::Second(_) => continue,
            };
        }
    };

    join(
        crate::ble_stack::ble_task(runner, &crate::ble_stack::NoopHandler),
        peri_task,
    )
    .await;
}

/// Reconnect to the saved central, falling back to seeking any central when it
/// does not answer.
async fn split_peripheral_advertise<'a, 'b, C: Controller + ExtAdvCmds>(
    id: usize,
    central_addr: Option<[u8; 6]>,
    peripheral: &mut Peripheral<'a, C, DefaultPacketPool>,
    server: &'b BleSplitPeripheralServer<'_>,
    seek_timeout: Duration,
) -> Result<GattConnection<'a, 'b, DefaultPacketPool>, BleHostError<C::Error>> {
    if let Some(addr) = central_addr {
        let directed = Adv::Directed(Address::random(addr));
        match advertise(peripheral, &server.server, directed, None, Duration::from_secs(10)).await {
            Err(BleHostError::BleHost(Error::Timeout)) => warn!("[adv] Try update central_addr"),
            result => return result,
        }
    }
    let seeking = Adv::SplitPeripheral { id: id as u8 };
    advertise(peripheral, &server.server, seeking, None, seek_timeout).await
}
