#[cfg(all(feature = "_ble", feature = "subrating"))]
use bt_hci::cmd::le::LeSetHostFeature;
#[cfg(feature = "_ble")]
use bt_hci::{cmd::le::LeRand, controller::ControllerCmdSync};
use embassy_futures::select::{Either, select};
#[cfg(not(feature = "_ble"))]
use embedded_io_async::{Read, Write};
use futures::FutureExt;
#[cfg(feature = "_ble")]
use trouble_host::prelude::*;

use super::SplitMessage;
use super::driver::{SplitReader, SplitWriter};
#[cfg(feature = "_ble")]
use crate::ble_stack::ExtAdvCmds;
#[cfg(feature = "dfu_split")]
use crate::dfu::{SPLIT_RESPONSE_CHANNEL, SplitResponse};
use crate::event::{
    BatteryStatusEvent, EventSubscriber, KeyboardEvent, LayerChangeEvent, LedIndicatorEvent, PointingEvent,
    SleepStateEvent, SubscribableEvent, publish_event,
};
#[cfg(feature = "dfu_split")]
use crate::event::{DfuCmd, DfuCmdEvent, DfuTarget};
#[cfg(feature = "display")]
use crate::event::{ModifierEvent, WpmUpdateEvent};
#[cfg(not(feature = "_ble"))]
use crate::split::serial::SerialSplitDriver;
use crate::state::update_status;
#[cfg(all(feature = "_ble", feature = "storage"))]
use crate::storage::schema::{PeerAddress, StorageItem};
#[cfg(all(feature = "_ble", feature = "storage"))]
use crate::storage::store_unchecked;

/// Run the split peripheral service. On BLE builds this owns the peripheral's
/// whole BLE stack, sized to its single link (the central) — nothing else
/// uses it.
///
/// On serial (`dfu_split`) builds the peripheral also takes its DFU download
/// and boot state partitions so over-the-split-link firmware updates can
/// write to them directly (no global registry).
///
/// # Arguments
///
/// * `id` - (optional) The id of the peripheral
/// * `controller` - (optional) The BLE controller
/// * `address` - (optional) The BLE address of this peripheral
/// * `serial` - (optional) serial port used to send peripheral split message. This argument is enabled only for serial split now
pub async fn run_rmk_split_peripheral<
    #[cfg(all(feature = "_ble", feature = "subrating"))] C: Controller + ExtAdvCmds + ControllerCmdSync<LeRand> + ControllerCmdSync<LeSetHostFeature>,
    #[cfg(all(feature = "_ble", not(feature = "subrating")))] C: Controller + ExtAdvCmds + ControllerCmdSync<LeRand>,
    #[cfg(not(feature = "_ble"))] S: Write + Read,
>(
    #[cfg(feature = "_ble")] id: usize,
    #[cfg(feature = "_ble")] controller: C,
    #[cfg(feature = "_ble")] address: [u8; 6],
    #[cfg(not(feature = "_ble"))] serial: S,
) {
    #[cfg(not(feature = "_ble"))]
    {
        let mut peripheral = SplitPeripheral::new(SerialSplitDriver::new(serial));

        loop {
            peripheral.run().await;
        }
    }

    #[cfg(feature = "_ble")]
    {
        crate::ble_stack::rng::init(&controller).await;
        // One central connection; ATT/SMP/signalling do not need dynamic L2CAP slots.
        let mut resources: HostResources<DefaultPacketPool, 1, 0> = HostResources::new();
        let stack = trouble_host::new(controller, &mut resources)
            .set_random_address(Address::random(address))
            .build();
        crate::split::ble::peripheral::initialize_nrf_ble_split_peripheral_and_run(id, &stack).await;
    }
}

/// The split peripheral instance.
pub(crate) struct SplitPeripheral<S: SplitWriter + SplitReader> {
    split_driver: S,
}

impl<S: SplitWriter + SplitReader> SplitPeripheral<S> {
    pub(crate) fn new(split_driver: S) -> Self {
        Self { split_driver }
    }

    /// Run the peripheral keyboard service.
    ///
    /// The peripheral uses the general matrix, does scanning and sends key events through `SplitWriter`.
    /// It also receives split messages from the central through `SplitReader`.
    pub(crate) async fn run(&mut self) {
        // Proactively announce our firmware hash so the central can detect
        // us even when it booted first and already gave up waiting for a query response.
        #[cfg(feature = "dfu_split")]
        {
            let hash = crate::dfu::read_embedded_firmware_hash();
            info!("dfu_split: announcing firmware hash {:#x}", hash);
            self.split_driver
                .write(&SplitMessage::FirmwareHashResponse(hash))
                .await
                .ok();
        }

        let mut key_sub = KeyboardEvent::subscriber();
        let mut pointing_sub = PointingEvent::subscriber();
        let mut battery_sub = BatteryStatusEvent::subscriber();
        #[cfg(all(feature = "split_peripheral_bootloader", not(feature = "_ble")))]
        if self.split_driver.write(&SplitMessage::PeripheralReady).await.is_err() {
            return;
        }

        loop {
            let read_message_to_send = async {
                crate::select_biased_with_feature! {
                    e = key_sub.next_message_pure().fuse() => SplitMessage::Key(e),
                    e = pointing_sub.next_message_pure().fuse() => SplitMessage::Pointing(e),
                    e = battery_sub.next_event().fuse() => SplitMessage::BatteryStatus(e),
                }
            };

            match select(self.split_driver.read(), read_message_to_send).await {
                Either::First(m) => match m {
                    // Process split messages from the central
                    Ok(split_message) => match split_message {
                        SplitMessage::ConnectionStatus(status) => {
                            trace!("Received central connection status: {:?}", status);
                            update_status(|c| *c = status);
                            // Report cached battery status when the central synchronizes its state.
                            self.split_driver
                                .write(&SplitMessage::BatteryStatus(
                                    crate::input_device::battery::current_battery_status().into(),
                                ))
                                .await
                                .ok();
                        }
                        #[cfg(all(feature = "_ble", feature = "storage"))]
                        SplitMessage::ClearPeer => {
                            // Clear the peer address
                            store_unchecked(StorageItem::PeerAddress(PeerAddress::new(0, false, [0; 6]))).await;
                        }
                        SplitMessage::KeyboardIndicator(indicator) => {
                            // Publish KeyboardIndicator event
                            publish_event(LedIndicatorEvent::new(
                                rmk_types::led_indicator::LedIndicator::from_bits(indicator),
                            ));
                        }
                        SplitMessage::Layer(layer) => {
                            // Publish Layer event
                            publish_event(LayerChangeEvent::new(layer));
                        }
                        #[cfg(feature = "display")]
                        SplitMessage::Wpm(wpm) => publish_event(WpmUpdateEvent::new(wpm)),
                        #[cfg(feature = "display")]
                        SplitMessage::Modifier(bits) => {
                            publish_event(ModifierEvent {
                                modifier: rmk_types::modifier::ModifierCombination::from_bits(bits),
                            });
                        }
                        SplitMessage::SleepState(sleeping) => {
                            publish_event(SleepStateEvent::new(sleeping));
                        }
                        #[cfg(feature = "split_peripheral_bootloader")]
                        SplitMessage::Bootloader => {
                            crate::boot::jump_to_bootloader();
                            return;
                        }
                        // --- dfu_split: firmware update handlers ---
                        #[cfg(feature = "dfu_split")]
                        SplitMessage::FirmwareHashQuery => {
                            let hash = crate::dfu::read_embedded_firmware_hash();
                            info!("dfu_split: hash query, responding with {:#x}", hash);
                            self.split_driver
                                .write(&SplitMessage::FirmwareHashResponse(hash))
                                .await
                                .ok();
                        }
                        #[cfg(feature = "dfu_split")]
                        SplitMessage::FirmwareChunk { offset, len, data } => {
                            let actual_len = (len as usize).min(data.0.len());
                            let chunk_data = &data.0[..actual_len];
                            let mut buf: heapless::Vec<u8, { crate::event::BLOCK_SIZE_DFU }> = heapless::Vec::new();
                            if buf.extend_from_slice(chunk_data).is_err() {
                                error!("dfu_split: chunk too large for DFU command buffer");
                                continue;
                            }
                            // The peripheral never receives Start(Local); the first chunk opens the session.
                            if offset == 0 {
                                publish_event(DfuCmdEvent(DfuCmd::Start(DfuTarget::Local)));
                            }
                            publish_event(DfuCmdEvent(DfuCmd::Write(DfuTarget::Local, offset, buf)));
                            // Wait for handler to finish write_chunk before sending ack
                            loop {
                                match SPLIT_RESPONSE_CHANNEL.receiver().receive().await {
                                    SplitResponse::Write(_) => break,
                                    _ => continue,
                                }
                            }
                            // Transport-Ack
                            let ack = SplitMessage::FirmwareChunkAck {
                                offset,
                                crc: crate::crc32::crc32(chunk_data),
                            };
                            self.split_driver.write(&ack).await.ok();
                        }
                        #[cfg(feature = "dfu_split")]
                        SplitMessage::FirmwareUpdateComplete => {
                            // Ask the handler (via Runnable) to compute CRC over flash.
                            publish_event(DfuCmdEvent(DfuCmd::ComputeCrc));
                            let dfu_crc = match loop {
                                match SPLIT_RESPONSE_CHANNEL.receiver().receive().await {
                                    SplitResponse::Crc(result) => break result,
                                    _ => continue,
                                }
                            } {
                                Ok(crc) => crc,
                                Err(()) => {
                                    error!("dfu_split: CRC computation failed, aborting verification");
                                    continue;
                                }
                            };
                            info!("dfu_split: DFU partition CRC: {:#010x}", dfu_crc);
                            let crc_msg = SplitMessage::FirmwareCrcReport(dfu_crc);
                            self.split_driver.write(&crc_msg).await.ok();
                            info!("dfu_split: CRC report sent");

                            let deadline = embassy_time::Instant::now() + embassy_time::Duration::from_secs(5);
                            let ok = loop {
                                match select(self.split_driver.read(), embassy_time::Timer::at(deadline)).await {
                                    Either::First(Ok(SplitMessage::FirmwareCrcOk)) => {
                                        info!("dfu_split: central confirmed CRC, resetting");
                                        break true;
                                    }
                                    Either::First(Ok(SplitMessage::FirmwareCrcFail)) => {
                                        warn!("dfu_split: central rejected CRC, stopping update");
                                        break false;
                                    }
                                    Either::First(Ok(_)) => {}
                                    Either::First(Err(e)) => {
                                        error!("read error: {:?}", e);
                                        break false;
                                    }
                                    Either::Second(_) => {
                                        error!("timeout");
                                        break false;
                                    }
                                }
                            };

                            if ok {
                                self.split_driver.write(&SplitMessage::FirmwareUpdateConfirm).await.ok();
                                embassy_time::Timer::after_millis(50).await;
                                // Handler does sanity check + mark_updated_and_reset.
                                publish_event(DfuCmdEvent(DfuCmd::Finish(DfuTarget::Local)));
                            }
                        }
                        #[cfg(feature = "dfu_split")]
                        SplitMessage::SystemReset => {
                            info!("dfu_split: received system reset from central");
                            crate::boot::reboot_keyboard();
                        }
                        _ => (),
                    },
                    Err(e) => {
                        error!("Split message read error: {:?}", e);
                        if let crate::split::driver::SplitDriverError::Disconnected = e {
                            break;
                        }
                    }
                },
                Either::Second(e) => {
                    debug!("Writing split message {:?} to central", e);
                    self.split_driver.write(&e).await.ok();
                }
            }
        }
    }
}

#[cfg(all(test, feature = "split_peripheral_bootloader"))]
mod tests {
    use core::cell::RefCell;

    use super::*;
    use crate::split::driver::SplitDriverError;

    #[test]
    fn peripheral_bootloader_announces_only_serial_sessions_before_exiting() {
        struct Link<'a> {
            command_pending: bool,
            writes: &'a RefCell<std::vec::Vec<SplitMessage>>,
        }
        impl SplitReader for Link<'_> {
            async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
                if core::mem::replace(&mut self.command_pending, false) {
                    Ok(SplitMessage::Bootloader)
                } else {
                    core::future::pending().await
                }
            }
        }
        impl SplitWriter for Link<'_> {
            async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
                self.writes.borrow_mut().push(message.clone());
                Ok(1)
            }
        }
        let writes = RefCell::new(std::vec::Vec::new());
        // The native boot function returns instead of resetting the host.
        crate::test_support::test_block_on(
            SplitPeripheral::new(Link {
                command_pending: true,
                writes: &writes,
            })
            .run(),
        );
        #[cfg(feature = "_ble")]
        assert!(writes.borrow().is_empty(), "BLE uses its existing connection lifecycle");
        #[cfg(not(feature = "_ble"))]
        assert!(matches!(writes.borrow().last(), Some(SplitMessage::PeripheralReady)));
    }
}
