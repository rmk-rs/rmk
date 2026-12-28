//! The abstracted driver layer of the split keyboard.
//!
use embassy_futures::select::{Either, select};
use futures::FutureExt;

use super::{PeripheralMatrixConfig, SplitMessage};
#[cfg(feature = "dfu_split")]
use crate::event::DfuCmdEvent;
use crate::event::{KeyboardEvent, KeyboardEventSource, SubscribableEvent, publish_event, publish_event_async};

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

/// Custom messages to send over a split link. Never yields one on BLE links,
/// which have characteristics for them.
pub(crate) struct OutgoingCustomMessages {
    #[cfg(all(feature = "custom_message", not(feature = "_ble")))]
    subscriber: <crate::custom_message::CustomMessageOut as SubscribableEvent>::Subscriber,
}

impl OutgoingCustomMessages {
    pub(crate) fn subscribe() -> Self {
        Self {
            #[cfg(all(feature = "custom_message", not(feature = "_ble")))]
            subscriber: crate::custom_message::CustomMessageOut::subscriber(),
        }
    }

    pub(crate) async fn next(&mut self) -> SplitMessage {
        #[cfg(all(feature = "custom_message", not(feature = "_ble")))]
        return SplitMessage::Custom(crate::event::EventSubscriber::next_event(&mut self.subscriber).await.0);
        #[cfg(not(all(feature = "custom_message", not(feature = "_ble"))))]
        core::future::pending().await
    }
}

/// PeripheralManager runs on the central and manages communication with one split peripheral.
/// It publishes input events from that peripheral and sends the central's state changes back.
pub(crate) struct PeripheralManager<T: SplitReader + SplitWriter> {
    /// Receiver
    pub(crate) transceiver: T,
    /// Peripheral id
    pub(crate) id: usize,
    /// Peripheral matrix size and offset within the central's keymap
    matrix_config: PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")]
    pub(crate) passthrough_crc: crate::crc32::Crc32,
    /// Whether to skip hash comparison and always flash firmware.
    #[cfg(feature = "dfu_split")]
    pub(crate) policy: crate::split::dfu::UpdatePolicy,
    /// Set after a chunk fails all retries — aborts subsequent writes.
    #[cfg(feature = "dfu_split")]
    pub(crate) dfu_aborted: bool,
}

impl<T: SplitReader + SplitWriter> PeripheralManager<T> {
    pub(crate) fn new(
        transceiver: T,
        id: usize,
        matrix_config: PeripheralMatrixConfig,
        #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
    ) -> Self {
        Self {
            transceiver,
            id,
            matrix_config,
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
        let mut custom_messages = OutgoingCustomMessages::subscribe();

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
                            let write = store_unchecked(StorageKey::peer_address(id), &PeerAddress::new(id, false, [0; 6]));
                            write.await;
                        }
                        SplitMessage::ClearPeer
                    },
                    e = sleep_sub.next_event().fuse() => SplitMessage::SleepState(e.0),
                    with_feature("display"): e = wpm_sub.next_event().fuse() => SplitMessage::Wpm(e.0),
                    with_feature("display"): e = modifier_sub.next_event().fuse() => SplitMessage::Modifier(e.modifier.into_bits()),
                    message = custom_messages.next().fuse() => message,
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
    async fn process_peripheral_message(&self, split_message: SplitMessage) {
        trace!("Got message from peripheral: {:?}", split_message);
        match split_message {
            SplitMessage::Key(e) => match e.source {
                KeyboardEventSource::Key(key_pos) => {
                    // Verify the row/col
                    if key_pos.row >= self.matrix_config.rows || key_pos.col >= self.matrix_config.cols {
                        error!("Invalid peripheral row/col: {} {}", key_pos.row, key_pos.col);
                        return;
                    }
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
            #[cfg(all(feature = "custom_message", not(feature = "_ble")))]
            SplitMessage::Custom(message) if message.target == crate::custom_message::CustomMessageTarget::Central => {
                publish_event(message)
            }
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

    #[cfg(all(feature = "custom_message", not(feature = "_ble")))]
    #[test]
    fn custom_messages_reach_their_target_over_serial() {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use embassy_futures::select::select;
        use embassy_futures::yield_now;

        use super::*;
        use crate::custom_message::{CustomMessage, CustomMessageTarget, send};
        use crate::split::peripheral::SplitPeripheral;
        use crate::test_support::test_block_on as block_on;

        struct FakeLink<'a> {
            incoming: VecDeque<SplitMessage>,
            sent: &'a RefCell<Vec<CustomMessageTarget>>,
        }

        impl SplitReader for FakeLink<'_> {
            async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
                match self.incoming.pop_front() {
                    Some(message) => Ok(message),
                    None => core::future::pending().await,
                }
            }
        }

        impl SplitWriter for FakeLink<'_> {
            async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
                if let SplitMessage::Custom(message) = message {
                    self.sent.borrow_mut().push(message.target);
                }
                Ok(0)
            }
        }

        let message = |target| CustomMessage::new(b"hi", target).unwrap();
        let sent = RefCell::new(Vec::new());
        let link = || FakeLink {
            incoming: [CustomMessageTarget::Central, CustomMessageTarget::Peripherals]
                .map(|target| SplitMessage::Custom(message(target)))
                .into(),
            sent: &sent,
        };
        let send_to = async |target| {
            // Let the link subscribe first.
            yield_now().await;
            send(message(target));
            for _ in 0..4 {
                yield_now().await;
            }
        };
        let mut delivered = CustomMessage::subscriber();

        let config = PeripheralMatrixConfig {
            rows: 1,
            cols: 1,
            row_offset: 0,
            col_offset: 0,
        };
        let central = PeripheralManager::new(link(), 0, config);
        block_on(select(central.run(), send_to(CustomMessageTarget::Peripherals)));
        assert_eq!(
            delivered.try_next_message_pure().unwrap().target,
            CustomMessageTarget::Central
        );
        assert!(delivered.try_next_message_pure().is_none());
        assert_eq!(sent.take(), [CustomMessageTarget::Peripherals]);

        let mut peripheral = SplitPeripheral::new(link());
        block_on(select(peripheral.run(), send_to(CustomMessageTarget::Central)));
        assert_eq!(
            delivered.try_next_message_pure().unwrap().target,
            CustomMessageTarget::Peripherals
        );
        assert!(delivered.try_next_message_pure().is_none());
        assert_eq!(sent.take(), [CustomMessageTarget::Central]);
    }
}
