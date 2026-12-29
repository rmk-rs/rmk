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
use crate::dfu::session::Session;
use crate::event::{
    ActiveLayerEvent, BatteryStatusEvent, EventSubscriber, KeyboardEvent, LedIndicatorEvent, PointingEvent, StateEvent,
    SubscribableEvent, publish_event,
};
#[cfg(feature = "dfu_split")]
use crate::event::{DfuCmd, DfuTarget};
#[cfg(feature = "display")]
use crate::event::{ModifierEvent, WpmEvent};
use crate::sleep::follow_central;
#[cfg(feature = "_ble")]
use crate::sleep::run_peripheral_sleep_manager;
#[cfg(feature = "_ble")]
use crate::split::ble::peripheral::initialize_nrf_ble_split_peripheral_and_run;
#[cfg(not(feature = "_ble"))]
use crate::split::serial::SerialSplitDriver;
use crate::state::update_status;
#[cfg(all(feature = "_ble", feature = "storage"))]
use crate::storage::schema::{PeerAddress, StorageKey};
#[cfg(all(feature = "_ble", feature = "storage"))]
use crate::storage::store_unchecked;

/// Run the split peripheral service. On BLE builds this owns the peripheral's
/// whole BLE stack, sized to its single link (the central) — nothing else
/// uses it.
///
/// With `dfu_split`, run the local FlashDfuHandler alongside this service.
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
        select(
            initialize_nrf_ble_split_peripheral_and_run(id, &stack),
            run_peripheral_sleep_manager(),
        )
        .await;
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
            let hash = crate::dfu::running_crc();
            info!("dfu_split: announcing firmware hash {:#x}", hash);
            self.split_driver
                .write(&SplitMessage::FirmwareHashResponse(hash))
                .await
                .ok();
        }

        #[cfg(feature = "dfu_split")]
        let mut download = None;
        #[cfg(feature = "dfu_split")]
        let mut last_chunk = None;
        // The split GATT link is not authenticated. Authorize the first
        // firmware block locally with the peripheral's top-left key.
        #[cfg(all(feature = "dfu_split", feature = "_ble"))]
        let mut dfu_key_held = false;

        let mut key_sub = KeyboardEvent::subscriber();
        let mut pointing_sub = PointingEvent::subscriber();
        let mut battery_sub = BatteryStatusEvent::subscriber();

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
                                .write(&SplitMessage::BatteryStatus(BatteryStatusEvent::current()))
                                .await
                                .ok();
                        }
                        #[cfg(all(feature = "_ble", feature = "storage"))]
                        SplitMessage::ClearPeer => {
                            // Clear the peer address
                            store_unchecked(StorageKey::peer_address(0), PeerAddress::new(0, false, [0; 6])).await;
                        }
                        SplitMessage::KeyboardIndicator(indicator) => {
                            // Publish KeyboardIndicator event
                            publish_event(LedIndicatorEvent::new(
                                rmk_types::led_indicator::LedIndicator::from_bits(indicator),
                            ));
                        }
                        SplitMessage::Layer(layer) => {
                            // Publish Layer event
                            publish_event(ActiveLayerEvent::new(layer));
                        }
                        #[cfg(feature = "display")]
                        SplitMessage::Wpm(wpm) => publish_event(WpmEvent::new(wpm)),
                        #[cfg(feature = "display")]
                        SplitMessage::Modifier(bits) => {
                            publish_event(ModifierEvent {
                                modifier: rmk_types::modifier::ModifierCombination::from_bits(bits),
                            });
                        }
                        SplitMessage::SleepState(state) => follow_central(state),
                        // --- dfu_split: firmware update handlers ---
                        #[cfg(feature = "dfu_split")]
                        SplitMessage::FirmwareHashQuery => {
                            let hash = crate::dfu::running_crc();
                            info!("dfu_split: hash query, responding with {:#x}", hash);
                            self.split_driver
                                .write(&SplitMessage::FirmwareHashResponse(hash))
                                .await
                                .ok();
                        }
                        #[cfg(feature = "dfu_split")]
                        SplitMessage::FirmwareChunk { offset, len, data } => {
                            let Some(chunk) = data.0.get(..len as usize) else {
                                continue;
                            };
                            let crc = crate::crc32::crc32(chunk);
                            // A notification may be lost after a successful write. Only
                            // acknowledge a retry of the last block, never program it twice.
                            if offset != 0 && last_chunk == Some((offset, crc)) {
                                self.split_driver
                                    .write(&SplitMessage::FirmwareChunkAck { offset, crc })
                                    .await
                                    .ok();
                                continue;
                            }
                            if offset == 0 {
                                #[cfg(feature = "_ble")]
                                if !dfu_key_held {
                                    self.split_driver.write(&SplitMessage::FirmwareCrcFail).await.ok();
                                    continue;
                                }
                                download = None;
                                if let Ok(session) = Session::claim() {
                                    session.start(DfuTarget::Local);
                                    download = Some(session);
                                }
                            }
                            let reply = if let Some(session) = &download
                                && let Ok(buf) = heapless::Vec::from_slice(chunk)
                                && session
                                    .request(DfuCmd::Write(DfuTarget::Local, offset, buf))
                                    .await
                                    .is_ok()
                            {
                                last_chunk = Some((offset, crc));
                                SplitMessage::FirmwareChunkAck { offset, crc }
                            } else {
                                download = None;
                                last_chunk = None;
                                SplitMessage::FirmwareCrcFail
                            };
                            self.split_driver.write(&reply).await.ok();
                        }
                        #[cfg(feature = "dfu_split")]
                        SplitMessage::FirmwareUpdateComplete => {
                            let Some(session) = download.take() else { continue };
                            last_chunk = None;
                            let Ok(crc) = session.request(DfuCmd::ComputeCrc).await else {
                                self.split_driver.write(&SplitMessage::FirmwareCrcFail).await.ok();
                                continue;
                            };
                            self.split_driver
                                .write(&SplitMessage::FirmwareCrcReport(crc))
                                .await
                                .ok();
                            let confirm = embassy_time::with_timeout(
                                embassy_time::Duration::from_secs(5),
                                self.split_driver.read(),
                            )
                            .await;
                            if matches!(confirm, Ok(Ok(SplitMessage::FirmwareCrcOk))) {
                                let reply = match session.request(DfuCmd::Finish(DfuTarget::Local, None)).await {
                                    Ok(_) => SplitMessage::FirmwareUpdateConfirm,
                                    Err(_) => SplitMessage::FirmwareCrcFail,
                                };
                                self.split_driver.write(&reply).await.ok();
                            }
                        }
                        #[cfg(all(feature = "dfu_split", not(feature = "_ble")))]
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
                    #[cfg(all(feature = "dfu_split", feature = "_ble"))]
                    if let SplitMessage::Key(key) = &e
                        && let crate::event::KeyboardEventSource::Key(pos) = key.source
                        && pos.row == 0
                        && pos.col == 0
                    {
                        dfu_key_held = key.pressed;
                    }
                    debug!("Writing split message {:?} to central", e);
                    self.split_driver.write(&e).await.ok();
                }
            }
        }
    }
}

#[cfg(all(test, feature = "dfu_split", feature = "_ble", feature = "storage"))]
mod tests {
    use embassy_sync::channel::Channel;

    use super::*;
    use crate::core_traits::Runnable;
    use crate::dfu::{FlashDfuHandler, FlashMutex, Partition};
    use crate::split::driver::SplitDriverError;
    use crate::split::{FirmwareChunkData, SPLIT_CHUNK_SIZE};
    use crate::test_support::{InMemoryFlash, test_block_on};

    struct Link {
        request: Channel<crate::RawMutex, SplitMessage, 1>,
        reply: Channel<crate::RawMutex, SplitMessage, 1>,
    }

    impl SplitReader for &Link {
        async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
            Ok(self.request.receive().await)
        }
    }
    impl SplitWriter for &Link {
        async fn write(&mut self, msg: &SplitMessage) -> Result<usize, SplitDriverError> {
            self.reply.send(msg.clone()).await;
            Ok(0)
        }
    }

    #[test]
    fn ble_dfu_requires_a_local_key_and_confirms_only_after_commit() {
        test_block_on(async {
            let flash = InMemoryFlash::<8192, 4096, 4>::new();
            let mutex = FlashMutex::new(crate::storage::async_flash_wrapper(flash.clone()));
            let state = Partition::new(&mutex, 4096, 4096);
            let mut handler = FlashDfuHandler::new(Partition::new(&mutex, 0, 4096), state.clone());
            let link = Link {
                request: Channel::new(),
                reply: Channel::new(),
            };
            let mut peripheral = SplitPeripheral::new(&link);
            let data = [1; SPLIT_CHUNK_SIZE];
            let block = SplitMessage::FirmwareChunk {
                offset: 0,
                len: SPLIT_CHUNK_SIZE as u16,
                data: FirmwareChunkData(data),
            };
            let encoded = crate::split::ble::GattSplitMessage::try_from(&block).unwrap();
            assert!(trouble_host::types::gatt_traits::AsGatt::as_gatt(&encoded).len() <= 244);
            let script = async {
                assert!(matches!(
                    link.reply.receive().await,
                    SplitMessage::FirmwareHashResponse(_)
                ));
                link.request.send(block.clone()).await;
                assert!(matches!(link.reply.receive().await, SplitMessage::FirmwareCrcFail));
                publish_event(KeyboardEvent::key(0, 0, true));
                assert!(matches!(link.reply.receive().await, SplitMessage::Key(_)));
                flash.fail_writes(true);
                link.request.send(block.clone()).await;
                assert!(matches!(link.reply.receive().await, SplitMessage::FirmwareCrcFail));
                flash.fail_writes(false);
                link.request.send(block).await;
                let expected = crate::crc32::crc32(&data);
                assert!(
                    matches!(link.reply.receive().await, SplitMessage::FirmwareChunkAck { offset: 0, crc } if crc == expected)
                );
                link.request.send(SplitMessage::FirmwareUpdateComplete).await;
                assert!(matches!(link.reply.receive().await, SplitMessage::FirmwareCrcReport(crc) if crc == expected));
                link.request.send(SplitMessage::FirmwareCrcOk).await;
                assert!(matches!(
                    link.reply.receive().await,
                    SplitMessage::FirmwareUpdateConfirm
                ));
                let mut buf = [0; 4];
                let mut flags = embassy_boot::FirmwareState::new(state, &mut buf);
                assert_eq!(flags.get_state().await.unwrap(), embassy_boot::State::Swap);
            };
            assert!(matches!(
                select(handler.run(), select(peripheral.run(), script)).await,
                Either::Second(Either::Second(()))
            ));
        });
    }
}
