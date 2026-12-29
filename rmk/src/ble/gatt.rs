use rmk_types::ble::BleState;
use rmk_types::led_indicator::LedIndicator;
use trouble_host::prelude::*;

use super::GATT_WRITE_BUFFER_SIZE;
use super::ble_server::{HidConnection, Server};
#[cfg(feature = "dongle")]
use super::dongle_event;
#[cfg(feature = "host")]
use super::host::{GattWriteResult, HostConnection};
#[cfg(feature = "passkey_entry")]
use super::passkey::{PasskeyInputState, next_gatt_event};
use crate::TOTAL_BLE_PROFILES;
use crate::ble_stack::profile::ProfileManager;
use crate::channel::LED_SIGNAL;
#[cfg(feature = "dongle")]
use crate::event::{DongleEvent, SleepStateEvent, StateEvent};
use crate::state::{set_ble_host_suspended, set_ble_state};
use crate::storage::schema::ProfileInfo;

/// Stream Events until the connection closes.
///
/// This function will handle the GATT events and process them.
/// This is how we interact with read and write requests.
pub(super) async fn gatt_events_task(
    server: &Server<'_>,
    hid: &HidConnection<'_, '_, '_>,
    profile_id: u8,
    profile_manager: &ProfileManager<TOTAL_BLE_PROFILES>,
    #[cfg(feature = "host")] host: Option<&HostConnection<'_>>,
) {
    let conn = hid.conn;
    let output_keyboard = &hid.service.output_keyboard;
    let hid_control_point = &hid.service.hid_control_point;
    let input_keyboard = &hid.service.input_keyboard;
    let mouse = &hid.service.mouse_report;
    let media = &hid.service.media_report;
    let system_control = &hid.service.system_report;

    #[cfg(feature = "passkey_entry")]
    let mut passkey_state = PasskeyInputState::new();

    loop {
        #[cfg(feature = "passkey_entry")]
        let Some(event) = next_gatt_event(conn, &mut passkey_state).await else {
            continue;
        };
        #[cfg(not(feature = "passkey_entry"))]
        let event = conn.next().await;

        match event {
            GattConnectionEvent::Disconnected { reason } => {
                #[cfg(feature = "passkey_entry")]
                passkey_state.clear();
                info!("[gatt] disconnected: {:?}", reason);
                break;
            }
            GattConnectionEvent::PairingComplete { bond: Some(_), .. }
            | GattConnectionEvent::PassKeyInput
            | GattConnectionEvent::BondLost
                if profile_id != crate::state::current_profile() =>
            {
                conn.raw().disconnect();
            }
            GattConnectionEvent::PairingComplete { security_level, bond } => {
                #[cfg(feature = "passkey_entry")]
                passkey_state.clear();
                info!("[gatt] pairing complete: {:?}", security_level);
                if let Some(bond_info) = bond {
                    let cccd_table = server
                        .get_client_att_table(conn.raw())
                        .and_then(|t| heapless::Vec::from_slice(t.raw()).ok())
                        .unwrap_or_default();
                    profile_manager.set_bond(ProfileInfo {
                        profile: profile_id,
                        info: bond_info,
                        removed: false,
                        cccd_table,
                    });
                }
            }
            GattConnectionEvent::PairingFailed(err) => {
                #[cfg(feature = "passkey_entry")]
                passkey_state.clear();
                error!("[gatt] pairing error: {:?}", err);
                conn.raw().disconnect();
            }
            GattConnectionEvent::Encrypted { security_level, .. } => {
                info!("[gatt] encrypted: {:?}", security_level);
                set_ble_state(profile_id, BleState::Connected);
            }
            GattConnectionEvent::PhyUpdateFailed { .. } | GattConnectionEvent::ConnectionParamsUpdateFailed { .. } => {
                warn!("[gatt] link parameter update failed");
            }
            GattConnectionEvent::Gatt { event: gatt_event } => {
                let mut cccd_updated = false;
                #[cfg(feature = "dongle")]
                let mut dongle_cccd_written = false;
                let result = match &gatt_event {
                    GattEvent::Read(event) => {
                        debug!("Read GATT Event: {:?}", event.handle());
                        let Ok(security_level) = conn.raw().security_level() else {
                            continue;
                        };
                        if security_level.encrypted() {
                            None
                        } else {
                            Some(AttErrorCode::INSUFFICIENT_ENCRYPTION)
                        }
                    }
                    GattEvent::Write(event) => {
                        #[cfg(all(feature = "dongle", feature = "custom_message"))]
                        let is_custom_message = event.handle() == server.dongle_event_service.custom_to_keyboard.handle;
                        #[cfg(not(all(feature = "dongle", feature = "custom_message")))]
                        let is_custom_message = false;
                        let Ok(security_level) = conn.raw().security_level() else {
                            continue;
                        };
                        let encrypted = security_level.encrypted();

                        // trouble-host 0.7 exposes written bytes via a closure; copy them out
                        // once so the dispatch below (which awaits) can use them freely.
                        let mut data_buf = [0u8; GATT_WRITE_BUFFER_SIZE];
                        let data_len = event.with_data(|_, data| {
                            let n = data.len().min(data_buf.len());
                            data_buf[..n].copy_from_slice(&data[..n]);
                            data.len()
                        });
                        let data = &data_buf[..data_len.min(data_buf.len())];
                        let mut control_point_write = false;
                        #[cfg(feature = "dongle")]
                        if profile_id == crate::channel::DONGLE_PROFILE
                            && Some(event.handle()) == server.dongle_event_service.event.cccd_handle
                        {
                            dongle_cccd_written = true;
                        }

                        if event.handle() == output_keyboard.handle {
                            if data_len == 1 {
                                let led_indicator = LedIndicator::from_bits(data[0]);
                                debug!("Got keyboard state: {:?}", led_indicator);
                                hid.leds.set(led_indicator);
                                if profile_id == crate::state::current_profile() {
                                    LED_SIGNAL.signal(led_indicator);
                                }
                            } else {
                                warn!("Wrong keyboard state data: {:?}", data);
                            }
                        } else if event.handle() == input_keyboard.cccd_handle.expect("No CCCD for input keyboard")
                            || event.handle() == mouse.cccd_handle.expect("No CCCD for mouse report")
                            || event.handle() == media.cccd_handle.expect("No CCCD for media report")
                            || event.handle() == system_control.cccd_handle.expect("No CCCD for system report")
                            || server.batteries.by_cccd(event.handle()).is_some()
                        {
                            cccd_updated = true;
                        } else if event.handle() == hid_control_point.handle {
                            control_point_write = true;
                        } else if is_custom_message {
                            #[cfg(all(feature = "dongle", feature = "custom_message"))]
                            match postcard::from_bytes::<crate::custom_message::CustomMessage>(data) {
                                Ok(message) => match message.target {
                                    #[cfg(feature = "split")]
                                    crate::custom_message::CustomMessageTarget::Peripherals => {
                                        crate::custom_message::send(message)
                                    }
                                    crate::custom_message::CustomMessageTarget::Central => {
                                        crate::event::publish_event(message)
                                    }
                                    _ => (),
                                },
                                Err(_) => warn!("[ble] undecodable custom message dropped"),
                            }
                        } else {
                            #[cfg(feature = "host")]
                            if let Some(host) = host {
                                match host.handle_write(event.handle(), data, encrypted).await {
                                    GattWriteResult::Handled => {}
                                    GattWriteResult::CccdWrite => cccd_updated = true,
                                    GattWriteResult::HidControlPoint => control_point_write = true,
                                    GattWriteResult::Unhandled => {
                                        debug!("Write GATT Event to Unknown: {:?}", event.handle())
                                    }
                                }
                            }
                            #[cfg(not(feature = "host"))]
                            debug!("Write GATT Event to Unknown: {:?}", event.handle());
                        }

                        if control_point_write {
                            info!("Write GATT Event to Control Point: {:?}", event.handle());
                            // Forward an HID Control Point write to sleep management.
                            // HID Class spec opcodes for the HID Control Point characteristic:
                            //   - 0: HID_CTRL_SUSPEND
                            //   - 1: HID_CTRL_EXIT_SUSPEND
                            if data_len == 1 {
                                match data[0] {
                                    0 => set_ble_host_suspended(profile_id, true),
                                    1 => set_ble_host_suspended(profile_id, false),
                                    _ => {}
                                }
                            }
                        }

                        if encrypted {
                            None
                        } else {
                            Some(AttErrorCode::INSUFFICIENT_ENCRYPTION)
                        }
                    }
                    GattEvent::Other(_) => None,
                    GattEvent::NotAllowed(_) => None,
                };

                // This step is also performed at drop(), but writing it explicitly is necessary
                // in order to ensure reply is sent.
                let result = if let Some(code) = result {
                    gatt_event.reject(code)
                } else {
                    server.prepare_name_read(&gatt_event, profile_id);
                    gatt_event.accept()
                };
                // Update CCCD table after processing the event
                if cccd_updated {
                    // When macOS wakes up from sleep mode, it won't send EXIT SUSPEND command
                    // So we need to monitor the host's suspend by using CCCD write event
                    set_ble_host_suspended(profile_id, false);

                    if let Some(table) = server.get_client_att_table(conn.raw())
                        && let Ok(bytes) = heapless::Vec::from_slice(table.raw())
                    {
                        profile_manager.update_profile_cccd_table(profile_id, &conn.raw().peer_identity(), bytes);
                    }
                }
                #[cfg(feature = "dongle")]
                if dongle_cccd_written {
                    // The dongle is only notified of changes, so tell it the current state once.
                    // `accept` subscribed it; before that, the notification would be dropped.
                    let state = DongleEvent::Sleep(SleepStateEvent::current());
                    dongle_event::notify(server, conn, &state).await;
                }
                match result {
                    Ok(reply) => reply.send().await,
                    Err(e) => warn!("[gatt] error sending response: {:?}", e),
                }
            }
            GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
                info!("[gatt] PhyUpdated: {:?}, {:?}", tx_phy, rx_phy)
            }
            GattConnectionEvent::ConnectionParamsUpdated {
                conn_interval,
                peripheral_latency,
                supervision_timeout,
            } => {
                info!(
                    "[gatt] ConnectionParamsUpdated: {:?}ms, {:?}, {:?}ms",
                    conn_interval.as_millis(),
                    peripheral_latency,
                    supervision_timeout.as_millis()
                );
            }
            GattConnectionEvent::RequestConnectionParams(req) => info!(
                "[gatt] RequestConnectionParams: interval: ({:?}, {:?})ms, {:?}, {:?}ms",
                req.params().min_connection_interval.as_millis(),
                req.params().max_connection_interval.as_millis(),
                req.params().max_latency,
                req.params().supervision_timeout.as_millis(),
            ),
            GattConnectionEvent::DataLengthUpdated {
                max_tx_octets,
                max_tx_time,
                max_rx_octets,
                max_rx_time,
            } => {
                info!(
                    "[gatt] DataLengthUpdated: tx/rx octets: ({:?}, {:?}), tx/rx time: ({:?}, {:?})",
                    max_tx_octets, max_rx_octets, max_tx_time, max_rx_time
                );
            }
            GattConnectionEvent::FrameSpaceUpdated {
                frame_space,
                initiator,
                phys,
                spacing_types,
            } => {
                info!(
                    "[gatt] FrameSpaceUpdated: {:?}, {:?}, {:?}, {:?}",
                    frame_space, initiator, phys, spacing_types
                );
            }
            GattConnectionEvent::ConnectionRateChanged {
                conn_interval,
                subrate_factor,
                peripheral_latency,
                continuation_number,
                supervision_timeout,
            } => {
                info!(
                    "[gatt] ConnectionRateChanged: {:?}ms, {:?}, {:?}, {:?}, {:?}ms",
                    conn_interval.as_millis(),
                    subrate_factor,
                    peripheral_latency,
                    continuation_number,
                    supervision_timeout.as_millis()
                );
            }
            GattConnectionEvent::SubratingParamsUpdated {
                subrate_factor,
                peripheral_latency,
                continuation_number,
                supervision_timeout,
            } => {
                info!(
                    "[gatt] SubratingParamsUpdated: {:?}, {:?}, {:?}, {:?}ms",
                    subrate_factor,
                    peripheral_latency,
                    continuation_number,
                    supervision_timeout.as_millis()
                );
            }
            GattConnectionEvent::PassKeyDisplay(pass_key) => info!("[gatt] PassKeyDisplay: {:?}", pass_key),
            GattConnectionEvent::PassKeyConfirm(pass_key) => info!("[gatt] PassKeyConfirm: {:?}", pass_key),
            GattConnectionEvent::PassKeyInput => {
                #[cfg(feature = "passkey_entry")]
                if crate::PASSKEY_ENTRY_ENABLED {
                    info!("[gatt] PassKeyInput: entering passkey entry mode");
                    passkey_state.begin();
                } else {
                    warn!("[gatt] PassKeyInput: disabled in config, cancelling pairing, this shouldn't happen");
                    if let Err(e) = conn.raw().pass_key_cancel() {
                        error!("[gatt] pass_key_cancel error: {:?}", e);
                    }
                }
                #[cfg(not(feature = "passkey_entry"))]
                warn!("[gatt] PassKeyInput event, should not happen")
            }
            GattConnectionEvent::BondLost => warn!("[gatt] BondLost"),
            GattConnectionEvent::OobRequest => warn!("[gatt] OobRequest"),
        }
    }
    info!("[gatt] task finished");
}
