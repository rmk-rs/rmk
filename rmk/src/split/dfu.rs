use rmk_types::dfu::DfuStatus;

use super::SplitMessage;
use super::driver::{PeripheralManager, SplitReader, SplitWriter};
use crate::event::{DfuCmd, DfuCmdEvent, DfuStatusEvent, DfuTarget, publish_event};

/// Defines how the central decides whether to flash a peripheral.
#[derive(Clone, Copy)]
pub enum UpdatePolicy {
    /// Compare the firmware hash — only flash when it differs.
    MatchHash,
    /// Always flash the firmware regardless of the current version.
    Force,
}

impl<T: SplitReader + SplitWriter> PeripheralManager<'_, T> {
    // The peripheral may announce its hash after the initial query timed out.
    pub(crate) async fn handle_proactive_hash(&mut self, hash: u32) {
        if let Some((firmware, expected)) = crate::dfu::get_firmware_update_data(self.id)
            && hash != expected
        {
            self.send_firmware_update(firmware, expected).await;
        }
    }

    /// Preserve ordinary input while a slow flash erase holds up the acknowledgement.
    async fn dfu_reply(&mut self) -> Result<SplitMessage, ()> {
        embassy_time::with_timeout(embassy_time::Duration::from_secs(5), async {
            loop {
                let msg = self.transceiver.read().await.map_err(|_| ())?;
                match msg {
                    SplitMessage::FirmwareChunkAck { .. }
                    | SplitMessage::FirmwareHashResponse(_)
                    | SplitMessage::FirmwareCrcReport(_)
                    | SplitMessage::FirmwareUpdateConfirm
                    | SplitMessage::FirmwareCrcFail => return Ok(msg),
                    other => self.process_peripheral_message(other).await,
                }
            }
        })
        .await
        .map_err(|_| ())?
    }

    async fn firmware_hash(&mut self) -> Result<u32, ()> {
        self.send(&SplitMessage::FirmwareHashQuery).await?;
        match self.dfu_reply().await? {
            SplitMessage::FirmwareHashResponse(hash) => Ok(hash),
            _ => Err(()),
        }
    }

    // Replies can arrive between host writes, when the main driver is reading.
    pub(crate) fn accept_chunk_reply(&mut self, reply: SplitMessage) {
        if let Some(queue) = &mut self.pending_acks
            && let SplitMessage::FirmwareChunkAck { offset, crc } = reply
            && queue.pop_front() == Some((offset, crc))
        {
            return;
        }
        self.pending_acks = None;
    }

    async fn drain_chunks(&mut self, all: bool) -> Result<(), ()> {
        loop {
            let queue = self.pending_acks.as_ref().ok_or(())?;
            if queue.is_empty() || (!all && !queue.is_full()) {
                return Ok(());
            }
            let reply = self.dfu_reply().await?;
            self.accept_chunk_reply(reply);
        }
    }

    async fn write_firmware(&mut self, offset: u32, bytes: &[u8]) -> Result<(), ()> {
        for (index, chunk) in bytes.chunks(super::SPLIT_CHUNK_SIZE).enumerate() {
            let offset = offset + (index * super::SPLIT_CHUNK_SIZE) as u32;
            let crc = crate::crc32::crc32(chunk);
            let mut buf = [0; super::SPLIT_CHUNK_SIZE];
            buf[..chunk.len()].copy_from_slice(chunk);
            let message = SplitMessage::FirmwareChunk {
                offset,
                len: chunk.len() as u16,
                data: super::FirmwareChunkData(buf),
            };
            if offset == 0 {
                self.pending_acks = Some(heapless::Deque::new());
            }
            self.drain_chunks(false).await?;
            self.send(&message).await?;
            self.pending_acks
                .as_mut()
                .ok_or(())?
                .push_back((offset, crc))
                .map_err(|_| ())?;
            // Check the peripheral's physical grant before queuing more data.
            if offset == 0 {
                self.drain_chunks(true).await?;
            }
            publish_event(DfuStatusEvent::new(DfuStatus::Downloading));
        }
        Ok(())
    }

    async fn finish_firmware(&mut self, expected: u32) -> Result<(), ()> {
        self.drain_chunks(true).await?;
        self.send(&SplitMessage::FirmwareUpdateComplete).await?;
        if !matches!(self.dfu_reply().await, Ok(SplitMessage::FirmwareCrcReport(crc)) if crc == expected) {
            self.send(&SplitMessage::FirmwareCrcFail).await.ok();
            return Err(());
        }
        self.send(&SplitMessage::FirmwareCrcOk).await?;
        match self.dfu_reply().await? {
            SplitMessage::FirmwareUpdateConfirm => {
                publish_event(DfuStatusEvent::new(DfuStatus::Finished));
                Ok(())
            }
            _ => Err(()),
        }
    }

    pub(crate) async fn handle_dfu_event(&mut self, event: DfuCmdEvent) {
        if event.0.target() != Some(DfuTarget::ForwardPeripheral(self.id as u8)) || !event.current() {
            return;
        }
        let result = match &event.0 {
            DfuCmd::Start(_) => {
                self.passthrough_crc = crate::crc32::Crc32::new();
                return;
            }
            DfuCmd::Write(_, offset, data) => {
                self.passthrough_crc.update(data);
                self.write_firmware(*offset, data)
                    .await
                    .map(|_| offset + data.len() as u32)
            }
            DfuCmd::Finish(_, expected) => {
                let crc = core::mem::take(&mut self.passthrough_crc).finalize();
                if expected.is_some_and(|hash| hash != crc) {
                    Err(())
                } else {
                    self.finish_firmware(crc).await.map(|_| crc)
                }
            }
            #[cfg(feature = "rynk")]
            DfuCmd::Hash(_) => self.firmware_hash().await,
            _ => return,
        };
        event.complete(result);
    }

    pub(crate) async fn check_firmware_update(&mut self) {
        let Some((firmware, expected)) = crate::dfu::get_firmware_update_data(self.id) else {
            return;
        };
        if matches!(self.policy, UpdatePolicy::Force) || self.firmware_hash().await != Ok(expected) {
            self.send_firmware_update(firmware, expected).await;
        }
    }

    async fn send_firmware_update(&mut self, firmware: &[u8], expected: u32) {
        if crate::crc32::crc32(firmware) == expected {
            for _ in 0..3 {
                publish_event(DfuStatusEvent::new(DfuStatus::Started));
                if self.write_firmware(0, firmware).await.is_ok() && self.finish_firmware(expected).await.is_ok() {
                    return;
                }
            }
        }
        publish_event(DfuStatusEvent::new(DfuStatus::Error));
    }
}

#[cfg(test)]
#[test]
fn split_download_checks_queued_replies_before_requesting_flash_crc() {
    use crate::split::PeripheralMatrixConfig;
    use crate::split::driver::{PeripheralKeys, SplitDriverError};

    #[derive(Default)]
    struct Link {
        acks: std::collections::VecDeque<SplitMessage>,
        peak: usize,
    }

    impl SplitWriter for Link {
        async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
            let SplitMessage::FirmwareChunk { offset, data, len } = message else {
                panic!("a rejected chunk must prevent completion");
            };
            self.acks.push_back(SplitMessage::FirmwareChunkAck {
                offset: *offset,
                crc: crate::crc32::crc32(&data.0[..*len as usize]),
            });
            self.peak = self.peak.max(self.acks.len());
            Ok(*len as usize)
        }
    }

    impl SplitReader for Link {
        async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
            self.acks.pop_front().ok_or(SplitDriverError::Disconnected)
        }
    }

    crate::test_support::test_block_on(async {
        let mut keys = PeripheralKeys::new(PeripheralMatrixConfig {
            rows: 1,
            cols: 1,
            row_offset: 0,
            col_offset: 0,
        });
        let mut manager = PeripheralManager::new(Link::default(), 0, &mut keys, UpdatePolicy::MatchHash);
        let chunk = [42; super::SPLIT_CHUNK_SIZE];
        manager.write_firmware(0, &chunk).await.unwrap();
        assert!(manager.transceiver.acks.is_empty());
        for i in 1..10 {
            manager.write_firmware(i * chunk.len() as u32, &chunk).await.unwrap();
        }
        assert_eq!(manager.transceiver.peak, 4);
        let reply = manager.transceiver.read().await.unwrap();
        manager.process_peripheral_message(reply).await;
        let Some(SplitMessage::FirmwareChunkAck { crc, .. }) = manager.transceiver.acks.back_mut() else {
            panic!("missing final acknowledgement");
        };
        *crc ^= 1;
        assert!(manager.finish_firmware(0).await.is_err());
    });
}
