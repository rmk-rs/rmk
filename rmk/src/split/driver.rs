//! The abstracted driver layer of the split keyboard.
//!
use embassy_futures::select::{Either, select};
use futures::FutureExt;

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

#[cfg(test)]
mod tests {
    use rmk_types::battery::ChargeState;

    use crate::event::{PeripheralBatteryEvent, SubscribableEvent};
    use crate::split::SplitMessage;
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

    #[cfg(feature = "split_peripheral_bootloader")]
    #[test]
    fn peripheral_bootloader_routes_only_to_the_target_and_releases_held_keys() {
        use core::cell::RefCell;

        use embassy_futures::select::{Either3, select3};
        use embassy_sync::blocking_mutex::raw::NoopRawMutex;
        use embassy_sync::channel::Channel;

        use super::{PeripheralManager, SplitDriverError, SplitReader, SplitWriter};
        use crate::event::{KeyboardEvent, PeripheralBootloaderEvent, publish_event};
        use crate::split::PeripheralMatrixConfig;

        struct Driver<'a> {
            incoming: &'a Channel<NoopRawMutex, SplitMessage, 32>,
            writes: &'a RefCell<std::vec::Vec<SplitMessage>>,
        }
        impl SplitReader for Driver<'_> {
            async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
                Ok(self.incoming.receive().await)
            }
        }
        impl SplitWriter for Driver<'_> {
            async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
                self.writes.borrow_mut().push(message.clone());
                Ok(1)
            }
        }

        let incoming = Channel::new();
        let writes = RefCell::new(std::vec::Vec::new());
        // A request made while no session exists must not boot a later session.
        publish_event(PeripheralBootloaderEvent { id: 0 });
        let matrix = PeripheralMatrixConfig {
            rows: 4,
            cols: 5,
            row_offset: 0,
            col_offset: 5,
        };
        let mut pressed_keys = crate::matrix_state::MatrixState::new(4, 5);
        let manager = PeripheralManager::new(
            Driver {
                incoming: &incoming,
                writes: &writes,
            },
            0,
            matrix,
            &mut pressed_keys,
            #[cfg(feature = "dfu_split")]
            crate::split::dfu::UpdatePolicy::MatchHash,
        );
        let mut keys = KeyboardEvent::subscriber();
        let received = RefCell::new(std::vec::Vec::new());
        let result = crate::test_support::test_block_on(select3(
            manager.run(),
            async {
                loop {
                    let event = keys.next_message_pure().await;
                    received.borrow_mut().push(event);
                }
            },
            async {
                // Manager subscriptions exist before this future is polled.
                publish_event(PeripheralBootloaderEvent { id: 1 });
                embassy_futures::yield_now().await;
                assert!(!writes.borrow().iter().any(|m| matches!(m, SplitMessage::Bootloader)));
                for row in 0..4 {
                    for col in 0..5 {
                        incoming
                            .send(SplitMessage::Key(KeyboardEvent::key(row, col, true)))
                            .await;
                    }
                }
                while received.borrow().len() < 20 {
                    embassy_futures::yield_now().await;
                }
                // One key is no longer down and must not receive another release.
                incoming.send(SplitMessage::Key(KeyboardEvent::key(0, 0, false))).await;
                while received.borrow().len() < 21 {
                    embassy_futures::yield_now().await;
                }
                publish_event(PeripheralBootloaderEvent { id: 0 });
                while !writes.borrow().iter().any(|m| matches!(m, SplitMessage::Bootloader)) {
                    embassy_futures::yield_now().await;
                }
                while received.borrow().len() < 40 {
                    embassy_futures::yield_now().await;
                }
                // In-flight input must not re-register a held key after cleanup.
                incoming.send(SplitMessage::Key(KeyboardEvent::key(1, 1, true))).await;
                embassy_futures::yield_now().await;
                assert_eq!(received.borrow().len(), 40);
                #[cfg(not(feature = "_ble"))]
                {
                    // A wired manager stays alive and resumes after the flashed application starts.
                    incoming.send(SplitMessage::PeripheralReady).await;
                    incoming.send(SplitMessage::Key(KeyboardEvent::key(2, 2, true))).await;
                    while received.borrow().len() < 41 {
                        embassy_futures::yield_now().await;
                    }
                }
            },
        ));
        assert!(
            matches!(result, Either3::Third(())),
            "the link must stay alive after queuing the request"
        );
        assert_eq!(
            writes
                .borrow()
                .iter()
                .filter(|m| matches!(m, SplitMessage::Bootloader))
                .count(),
            1
        );
        let received = received.into_inner();
        #[cfg(not(feature = "_ble"))]
        {
            assert_eq!(received.len(), 41);
            assert_eq!(received.last(), Some(&KeyboardEvent::key(2, 7, true)));
        }
        #[cfg(feature = "_ble")]
        assert_eq!(received.len(), 40);
        for row in 0..4 {
            for col in 5..10 {
                assert_eq!(
                    received
                        .iter()
                        .filter(|e| **e == KeyboardEvent::key(row, col, false))
                        .count(),
                    1
                );
            }
        }
    }

    #[cfg(all(feature = "split_peripheral_bootloader", feature = "_ble"))]
    #[test]
    fn peripheral_bootloader_accepts_input_on_a_new_ble_session() {
        use super::{PeripheralManager, SplitDriverError, SplitReader, SplitWriter};
        use crate::event::KeyboardEvent;
        use crate::split::PeripheralMatrixConfig;

        struct Driver;
        impl SplitReader for Driver {
            async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
                core::future::pending().await
            }
        }
        impl SplitWriter for Driver {
            async fn write(&mut self, _: &SplitMessage) -> Result<usize, SplitDriverError> {
                Ok(1)
            }
        }

        let matrix = PeripheralMatrixConfig {
            rows: 1,
            cols: 1,
            row_offset: 0,
            col_offset: 1,
        };
        let mut keys = KeyboardEvent::subscriber();
        let mut pressed_keys = crate::matrix_state::MatrixState::new(1, 1);
        crate::test_support::test_block_on(async {
            {
                let mut manager = PeripheralManager::new(Driver, 0, matrix, &mut pressed_keys);
                manager.send(&SplitMessage::Bootloader).await.unwrap();
                manager
                    .process_peripheral_message(SplitMessage::Key(KeyboardEvent::key(0, 0, true)))
                    .await;
                assert_eq!(keys.try_next_message_pure(), None);
            }

            // BLE reconnects create a fresh manager rather than waiting for a wire message.
            let mut reconnected = PeripheralManager::new(Driver, 0, matrix, &mut pressed_keys);
            reconnected
                .process_peripheral_message(SplitMessage::Key(KeyboardEvent::key(0, 0, true)))
                .await;
        });
        assert_eq!(keys.try_next_message_pure(), Some(KeyboardEvent::key(0, 1, true)));
    }

    #[cfg(feature = "split_peripheral_bootloader")]
    #[test]
    fn peripheral_bootloader_failed_write_does_not_suppress_live_input() {
        use super::{PeripheralManager, SplitDriverError, SplitReader, SplitWriter};
        use crate::event::KeyboardEvent;
        use crate::split::PeripheralMatrixConfig;

        struct FailedWrite;
        impl SplitReader for FailedWrite {
            async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
                core::future::pending().await
            }
        }
        impl SplitWriter for FailedWrite {
            async fn write(&mut self, _: &SplitMessage) -> Result<usize, SplitDriverError> {
                Err(SplitDriverError::BleError(1))
            }
        }
        let mut pressed_keys = crate::matrix_state::MatrixState::new(1, 1);
        let mut manager = PeripheralManager::new(
            FailedWrite,
            0,
            PeripheralMatrixConfig {
                rows: 1,
                cols: 1,
                row_offset: 0,
                col_offset: 1,
            },
            &mut pressed_keys,
            #[cfg(feature = "dfu_split")]
            crate::split::dfu::UpdatePolicy::MatchHash,
        );
        let mut keys = KeyboardEvent::subscriber();
        crate::test_support::test_block_on(async {
            assert!(manager.send(&SplitMessage::Bootloader).await.is_err());
            manager
                .process_peripheral_message(SplitMessage::Key(KeyboardEvent::key(0, 0, true)))
                .await;
        });
        assert_eq!(keys.try_next_message_pure(), Some(KeyboardEvent::key(0, 1, true)));
    }
}

/// PeripheralManager runs on the central and manages communication with one split peripheral.
/// It publishes input events from that peripheral and sends the central's state changes back.
pub(crate) struct PeripheralManager<'a, T: SplitReader + SplitWriter> {
    /// Receiver
    pub(crate) transceiver: T,
    /// Peripheral id
    pub(crate) id: usize,
    /// This peripheral's matrix size and placement in the central's keymap
    matrix_config: PeripheralMatrixConfig,
    pressed_keys: &'a mut MatrixState,
    #[cfg(feature = "split_peripheral_bootloader")]
    booting: bool,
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
        matrix_config: PeripheralMatrixConfig,
        pressed_keys: &'a mut MatrixState,
        #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
    ) -> Self {
        Self {
            transceiver,
            matrix_config,
            id,
            pressed_keys,
            #[cfg(feature = "split_peripheral_bootloader")]
            booting: false,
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
        #[cfg(feature = "split_peripheral_bootloader")]
        if matches!(msg, SplitMessage::Bootloader) {
            release_pressed_keys(self.pressed_keys, self.matrix_config).await;
        }
        debug!("Sending message to peripheral {}: {:?}", self.id, msg);
        match self.transceiver.write(msg).await {
            Ok(_) => {
                #[cfg(feature = "split_peripheral_bootloader")]
                if matches!(msg, SplitMessage::Bootloader) {
                    self.booting = true;
                }
                Ok(())
            }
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
        use crate::event::EventSubscriber;

        let mut indicator_sub = crate::event::LedIndicatorEvent::subscriber();
        let mut layer_sub = crate::event::LayerChangeEvent::subscriber();
        // Subscribe before the initial send so any change racing past the
        // snapshot is still delivered to us.
        let mut connection_sub = crate::event::ConnectionStatusChangeEvent::subscriber();
        #[cfg(feature = "_ble")]
        let mut clear_peer_sub = crate::event::ClearPeerEvent::subscriber();
        #[cfg(feature = "display")]
        let mut wpm_sub = crate::event::WpmUpdateEvent::subscriber();
        #[cfg(feature = "display")]
        let mut modifier_sub = crate::event::ModifierEvent::subscriber();
        let mut sleep_sub = crate::event::SleepStateEvent::subscriber();
        #[cfg(feature = "split_peripheral_bootloader")]
        let mut bootloader_sub = crate::event::PeripheralBootloaderEvent::subscriber();
        #[cfg(feature = "dfu_split")]
        let mut dfu_sub = DfuCmdEvent::subscriber();

        // Send the current state when the session starts.
        for message in [
            SplitMessage::ConnectionStatus(crate::state::current_connection_status()),
            SplitMessage::KeyboardIndicator(crate::state::current_led_indicator().into_bits()),
            SplitMessage::SleepState(crate::state::current_sleep_state()),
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
                    with_feature("split_peripheral_bootloader"): _ = async {
                        loop {
                            if bootloader_sub.next_event().await.id as usize == self.id && !self.booting {
                                break;
                            }
                        }
                    }.fuse() => SplitMessage::Bootloader,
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
        #[cfg(feature = "split_peripheral_bootloader")]
        if self.booting && matches!(split_message, SplitMessage::Key(_) | SplitMessage::Pointing(_)) {
            return;
        }
        match split_message {
            #[cfg(all(feature = "split_peripheral_bootloader", not(feature = "_ble")))]
            SplitMessage::PeripheralReady => self.booting = false,
            SplitMessage::Key(e) => match e.source {
                KeyboardEventSource::Key(key_pos) => {
                    // Verify the row/col
                    if key_pos.row >= self.matrix_config.rows || key_pos.col >= self.matrix_config.cols {
                        error!("Invalid peripheral row/col: {} {}", key_pos.row, key_pos.col);
                        return;
                    }
                    self.pressed_keys.update(&e);
                    publish_event_async(KeyboardEvent::key(
                        key_pos.row + self.matrix_config.row_offset,
                        key_pos.col + self.matrix_config.col_offset,
                        e.pressed,
                    ))
                    .await;
                }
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

/// Release a session's matrix positions after its input-forwarding future has stopped.
pub(crate) async fn release_pressed_keys(pressed_keys: &mut MatrixState, matrix: PeripheralMatrixConfig) {
    for row in 0..matrix.rows {
        for col in 0..matrix.cols {
            if pressed_keys.read(row, col) {
                publish_event_async(KeyboardEvent::key(
                    row + matrix.row_offset,
                    col + matrix.col_offset,
                    false,
                ))
                .await;
                pressed_keys.update(&KeyboardEvent::key(row, col, false));
            }
        }
    }
}
