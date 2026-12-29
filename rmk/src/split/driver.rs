//! The abstracted driver layer of the split keyboard.
//!
use embassy_futures::select::{Either, select};
use futures::FutureExt;
use rmk_types::key_position::KeyPos;

use super::{PeripheralMatrixConfig, SplitMessage};
#[cfg(feature = "dfu_split")]
use crate::event::DfuCmdEvent;
use crate::event::{KeyboardEvent, KeyboardEventSource, SubscribableEvent, publish_event, publish_event_async};
use crate::matrix_state::MatrixState;

#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum SplitDriverError {
    SerialError,
    EmptyMessage,
    DeserializeError,
    SerializeError,
    BleError(u8),
    Disconnected,
}

/// Split message reader from other split devices
pub(crate) trait SplitReader {
    async fn read(&mut self) -> Result<SplitMessage, SplitDriverError>;
}

/// Split message writer to other split devices
pub(crate) trait SplitWriter {
    async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError>;
}

/// Forwards one peripheral's keys to the central's keymap and tracks which are held.
pub(crate) struct PeripheralKeys {
    matrix_config: PeripheralMatrixConfig,
    pressed: MatrixState,
}

impl PeripheralKeys {
    pub(crate) fn new(matrix_config: PeripheralMatrixConfig) -> Self {
        Self {
            matrix_config,
            pressed: MatrixState::new(matrix_config.rows as usize, matrix_config.cols as usize),
        }
    }

    async fn forward(&mut self, pos: KeyPos, pressed: bool) {
        let Some(index) = self.pressed.index(pos.row, pos.col) else {
            error!("Invalid peripheral row/col: {} {}", pos.row, pos.col);
            return;
        };
        publish_event_async(KeyboardEvent::key(
            pos.row + self.matrix_config.row_offset,
            pos.col + self.matrix_config.col_offset,
            pressed,
        ))
        .await;
        // Record only once published, so a session cancelled mid-publish
        // never leaves a release for a press the keymap didn't see.
        self.pressed.set(index, pressed);
    }

    pub(crate) async fn release_all(self) {
        for row in 0..self.matrix_config.rows {
            for col in 0..self.matrix_config.cols {
                if self.pressed.read(row, col) {
                    publish_event_async(KeyboardEvent::key(
                        row + self.matrix_config.row_offset,
                        col + self.matrix_config.col_offset,
                        false,
                    ))
                    .await;
                }
            }
        }
    }
}

/// PeripheralManager runs on the central and manages communication with one split peripheral.
/// It publishes input events from that peripheral and sends the central's state changes back.
pub(crate) struct PeripheralManager<'a, T: SplitReader + SplitWriter> {
    /// Receiver
    pub(crate) transceiver: T,
    /// Peripheral id
    pub(crate) id: usize,
    /// Keys this peripheral holds
    keys: &'a mut PeripheralKeys,
    #[cfg(feature = "dfu_split")]
    pub(crate) passthrough_crc: crate::crc32::Crc32,
    /// Expected (offset, CRC) replies. An invalid reply fails this download.
    #[cfg(feature = "dfu_split")]
    pub(crate) pending_acks: Option<heapless::Deque<(u32, u32), 4>>,
    /// Whether to skip hash comparison and always flash firmware.
    #[cfg(feature = "dfu_split")]
    pub(crate) policy: crate::split::dfu::UpdatePolicy,
}

impl<'a, T: SplitReader + SplitWriter> PeripheralManager<'a, T> {
    pub(crate) fn new(
        transceiver: T,
        id: usize,
        keys: &'a mut PeripheralKeys,
        #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
    ) -> Self {
        Self {
            transceiver,
            id,
            keys,
            #[cfg(feature = "dfu_split")]
            passthrough_crc: crate::crc32::Crc32::new(),
            #[cfg(feature = "dfu_split")]
            pending_acks: None,
            #[cfg(feature = "dfu_split")]
            policy,
        }
    }

    /// Send a message to the peripheral, returning Err on disconnect.
    pub(crate) async fn send(&mut self, msg: &SplitMessage) -> Result<(), ()> {
        debug!("Sending message to peripheral {}: {:?}", self.id, msg);
        match self.transceiver.write(msg).await {
            Ok(_) => Ok(()),
            Err(SplitDriverError::Disconnected) => Err(()),
            Err(e) => {
                error!("SplitDriver write error: {:?}", e);
                Err(())
            }
        }
    }

    /// Run the manager.
    ///
    /// The manager receives from the peripheral and publishes input events.
    /// It also syncs the central's `ConnectionStatus` to the peripheral on every
    /// change as an informational signal
    pub(crate) async fn run(mut self) {
        use crate::event::{EventSubscriber, StateEvent};

        let mut indicator_sub = crate::event::LedIndicatorEvent::subscriber();
        let mut layer_sub = crate::event::ActiveLayerEvent::subscriber();
        // Subscribe before the initial send so any change racing past the
        // snapshot is still delivered to us.
        let mut connection_sub = crate::event::ConnectionStatusChangeEvent::subscriber();
        #[cfg(feature = "_ble")]
        let mut clear_peer_sub = crate::event::ClearPeerEvent::subscriber();
        #[cfg(feature = "display")]
        let mut wpm_sub = crate::event::WpmEvent::subscriber();
        #[cfg(feature = "display")]
        let mut modifier_sub = crate::event::ModifierEvent::subscriber();
        let mut sleep_sub = crate::event::SleepStateEvent::subscriber();
        #[cfg(feature = "dfu_split")]
        let mut dfu_sub = DfuCmdEvent::subscriber();

        // Send the current state when the session starts.
        for message in [
            SplitMessage::ConnectionStatus(crate::state::current_connection_status()),
            SplitMessage::KeyboardIndicator(crate::event::LedIndicatorEvent::current().0.into_bits()),
            SplitMessage::SleepState(crate::event::SleepStateEvent::current().0),
        ] {
            if self.send(&message).await.is_err() {
                return;
            }
        }

        #[cfg(feature = "dfu_split")]
        self.check_firmware_update().await;

        loop {
            // Use select_biased_with_feature to handle feature-gated subscriber arms
            let next_event_to_peri = async {
                crate::select_biased_with_feature! {
                    e = indicator_sub.next_event().fuse() => SplitMessage::KeyboardIndicator(e.0.into_bits()),
                    e = layer_sub.next_event().fuse() => SplitMessage::Layer(e.0),
                    e = connection_sub.next_event().fuse() => SplitMessage::ConnectionStatus(e.0),
                    with_feature("_ble"): _ = clear_peer_sub.next_event().fuse() => {
                        #[cfg(feature = "storage")]
                        {
                            use crate::storage::schema::{PeerAddress, StorageKey};
                            use crate::storage::store_unchecked;
                            let id = self.id as u8;
                            store_unchecked(StorageKey::peer_address(id), PeerAddress::new(id, false, [0; 6])).await;
                        }
                        SplitMessage::ClearPeer
                    },
                    e = sleep_sub.next_event().fuse() => SplitMessage::SleepState(e.0),
                    with_feature("display"): e = wpm_sub.next_event().fuse() => SplitMessage::Wpm(e.0),
                    with_feature("display"): e = modifier_sub.next_event().fuse() => SplitMessage::Modifier(e.modifier.into_bits()),
                }
            };

            #[cfg(feature = "dfu_split")]
            let event_or_signal = select(next_event_to_peri, dfu_sub.next_message_pure()).fuse();
            #[cfg(not(feature = "dfu_split"))]
            let event_or_signal = next_event_to_peri;

            match select(self.transceiver.read(), event_or_signal).await {
                Either::First(read_result) => match read_result {
                    #[cfg(feature = "dfu_split")]
                    Ok(SplitMessage::FirmwareHashResponse(hash)) => {
                        self.handle_proactive_hash(hash).await;
                    }
                    Ok(split_message) => self.process_peripheral_message(split_message).await,
                    Err(e) => error!("Peripheral message read error: {:?}", e),
                },
                #[cfg(feature = "dfu_split")]
                Either::Second(Either::First(msg)) => {
                    if self.send(&msg).await.is_err() {
                        return;
                    }
                }
                #[cfg(feature = "dfu_split")]
                Either::Second(Either::Second(cmd_event)) => {
                    self.handle_dfu_event(cmd_event).await;
                }
                #[cfg(not(feature = "dfu_split"))]
                Either::Second(msg) => {
                    if self.send(&msg).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Process a single message from the peripheral.
    pub(crate) async fn process_peripheral_message(&mut self, split_message: SplitMessage) {
        trace!("Got message from peripheral: {:?}", split_message);
        match split_message {
            SplitMessage::Key(e) => match e.source {
                KeyboardEventSource::Key(pos) => self.keys.forward(pos, e.pressed).await,
                _ => publish_event_async(e).await,
            },
            // Non-key events are drop-on-full to keep the split read loop responsive.
            SplitMessage::Pointing(e) => publish_event(e),
            SplitMessage::BatteryStatus(state) => crate::state::set_peripheral_battery(self.id, state.0),
            #[cfg(feature = "dfu_split")]
            SplitMessage::FirmwareHashResponse(hash) => {
                info!("dfu_split: stale hash response ({:#x}) in event loop", hash);
            }
            #[cfg(feature = "dfu_split")]
            reply @ (SplitMessage::FirmwareChunkAck { .. } | SplitMessage::FirmwareCrcFail) => {
                self.accept_chunk_reply(reply);
            }
            #[cfg(feature = "dfu_split")]
            SplitMessage::FirmwareUpdateConfirm => {
                info!("dfu_split: stale update confirm in event loop, ignoring");
            }
            _ => warn!("{:?} should not come from peripheral", split_message),
        }
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::battery::ChargeState;
    use rmk_types::key_position::KeyPos;

    use super::PeripheralKeys;
    use crate::event::{KeyboardEvent, PeripheralBatteryEvent, SubscribableEvent};
    use crate::split::{PeripheralMatrixConfig, SplitMessage};
    use crate::state::{current_peripheral_battery_status, set_peripheral_battery};

    #[test]
    fn caches_latest_peripheral_battery_status() {
        let mut subscriber = PeripheralBatteryEvent::subscriber();
        let status = rmk_types::battery::BatteryStatus::Available {
            charge_state: ChargeState::Discharging,
            level: Some(73),
        };

        set_peripheral_battery(0, status);

        assert_eq!(current_peripheral_battery_status(0), Some(status));
        assert_eq!(current_peripheral_battery_status(crate::NUM_SPLIT_PERIPHERALS), None);
        let event = subscriber.try_next_message_pure().unwrap();
        assert_eq!(event.id, 0);
        assert_eq!(event.state.0, status);
    }

    // Battery reporting must remain available on serial and other non-BLE split links.
    #[test]
    fn battery_status_round_trips_through_split_message() {
        let status = rmk_types::battery::BatteryStatus::Available {
            charge_state: ChargeState::Charging,
            level: None,
        };
        let mut buffer = [0; crate::split::SPLIT_MESSAGE_MAX_SIZE];
        let encoded = postcard::to_slice(&SplitMessage::BatteryStatus(status.into()), &mut buffer).unwrap();
        let decoded: SplitMessage = postcard::from_bytes(encoded).unwrap();
        assert!(matches!(decoded, SplitMessage::BatteryStatus(event) if event.0 == status));
    }

    #[test]
    fn release_all_releases_held_keys_at_central_positions() {
        let mut events = KeyboardEvent::subscriber();
        crate::test_support::test_block_on(async {
            let mut keys = PeripheralKeys::new(PeripheralMatrixConfig {
                rows: 2,
                cols: 9,
                row_offset: 1,
                col_offset: 3,
            });
            keys.forward(KeyPos { row: 0, col: 0 }, true).await;
            keys.forward(KeyPos { row: 1, col: 8 }, true).await;
            keys.forward(KeyPos { row: 0, col: 0 }, false).await;
            keys.release_all().await;
        });
        for expected in [
            KeyboardEvent::key(1, 3, true),
            KeyboardEvent::key(2, 11, true),
            KeyboardEvent::key(1, 3, false),
            KeyboardEvent::key(2, 11, false),
        ] {
            assert_eq!(events.try_next_message_pure(), Some(expected));
        }
        assert_eq!(events.try_next_message_pure(), None);
    }
}
