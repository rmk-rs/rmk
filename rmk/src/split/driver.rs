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

/// The keys one peripheral holds, in its own matrix coordinates. This is the only
/// place that maps them to the peripheral's region of the central's keymap.
///
/// The caller owns it outside the session, so that after the session ends,
/// including by cancellation, it can release what is still held.
pub(crate) struct PeripheralKeys {
    /// This peripheral's matrix size and placement in the central's keymap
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

    async fn forward(&mut self, event: KeyboardEvent, pos: KeyPos) {
        if pos.row >= self.matrix_config.rows || pos.col >= self.matrix_config.cols {
            error!("Invalid peripheral row/col: {} {}", pos.row, pos.col);
            return;
        }
        publish_event_async(KeyboardEvent::key(
            pos.row + self.matrix_config.row_offset,
            pos.col + self.matrix_config.col_offset,
            event.pressed,
        ))
        .await;
        // Record only once published, so a session cancelled mid-publish
        // never leaves a release for a press the keymap didn't see.
        self.pressed.update(&event);
    }

    /// Release every key still held, so a held layer or modifier key doesn't
    /// stay active once the peripheral's session has ended.
    pub(crate) async fn release_all(&mut self) {
        for row in 0..self.matrix_config.rows {
            for col in 0..self.matrix_config.cols {
                if self.pressed.read(row, col) {
                    publish_event_async(KeyboardEvent::key(
                        row + self.matrix_config.row_offset,
                        col + self.matrix_config.col_offset,
                        false,
                    ))
                    .await;
                    self.pressed.update(&KeyboardEvent::key(row, col, false));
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
    /// Keys this peripheral holds, owned by the caller beyond the session
    keys: &'a mut PeripheralKeys,
    #[cfg(feature = "dfu_split")]
    pub(crate) passthrough_crc: crate::crc32::Crc32,
    /// Whether to skip hash comparison and always flash firmware.
    #[cfg(feature = "dfu_split")]
    pub(crate) policy: crate::split::dfu::UpdatePolicy,
    /// Set after a chunk fails all retries — aborts subsequent writes.
    #[cfg(feature = "dfu_split")]
    pub(crate) dfu_aborted: bool,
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
            policy,
            #[cfg(feature = "dfu_split")]
            dfu_aborted: false,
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
                            use crate::storage::schema::{PeerAddress, StorageItem};
                            use crate::storage::store_unchecked;
                            store_unchecked(StorageItem::PeerAddress(PeerAddress::new(self.id as u8, false, [0; 6]))).await;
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
    async fn process_peripheral_message(&mut self, split_message: SplitMessage) {
        trace!("Got message from peripheral: {:?}", split_message);
        match split_message {
            SplitMessage::Key(e) => match e.source {
                KeyboardEventSource::Key(pos) => self.keys.forward(e, pos).await,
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
            SplitMessage::FirmwareChunkAck { offset, crc: _ } => {
                info!("dfu_split: stale chunk ack (offset {}) in event loop, ignoring", offset);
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
    use embassy_futures::select::{Either, select};
    use rmk_types::battery::ChargeState;

    use super::{PeripheralKeys, PeripheralManager, SplitDriverError, SplitReader, SplitWriter};
    use crate::event::{EventSubscriber, KeyboardEvent, PeripheralBatteryEvent, SubscribableEvent};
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

    /// Delivers `incoming` in order, then stays silent like a link that has gone quiet.
    struct ScriptedLink(std::vec::Vec<SplitMessage>);

    impl SplitReader for ScriptedLink {
        async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
            if self.0.is_empty() {
                core::future::pending().await
            } else {
                Ok(self.0.remove(0))
            }
        }
    }

    impl SplitWriter for ScriptedLink {
        async fn write(&mut self, _: &SplitMessage) -> Result<usize, SplitDriverError> {
            Ok(1)
        }
    }

    #[test]
    fn session_end_releases_held_keys_at_central_positions() {
        let matrix = PeripheralMatrixConfig {
            rows: 2,
            cols: 9,
            row_offset: 1,
            col_offset: 3,
        };
        let mut keys = KeyboardEvent::subscriber();
        crate::test_support::test_block_on(async {
            let mut peripheral_keys = PeripheralKeys::new(matrix);
            let manager = PeripheralManager::new(
                ScriptedLink(std::vec![SplitMessage::Key(KeyboardEvent::key(1, 8, true))]),
                0,
                &mut peripheral_keys,
                #[cfg(feature = "dfu_split")]
                crate::split::dfu::UpdatePolicy::MatchHash,
            );
            // Cancel the session once the press is through, as a dropped link does.
            let Either::Second(pressed) = select(manager.run(), keys.next_event()).await else {
                unreachable!("the scripted link never ends the session")
            };
            assert_eq!(pressed, KeyboardEvent::key(2, 11, true));

            peripheral_keys.release_all().await;
            assert_eq!(keys.try_next_message_pure(), Some(KeyboardEvent::key(2, 11, false)));
        });
    }
}
