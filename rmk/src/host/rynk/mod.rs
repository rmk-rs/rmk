//! Rynk host service — RMK-native protocol server.
//!
//! `RynkService` owns the global keyboard state and dispatch policy. Each
//! [`run`](RynkService::run) keeps its own authorization, frame buffer,
//! handshake and topic subscriptions.

mod handlers;
mod topics;

use embassy_futures::select::{Either, select};
use embedded_io_async::{Read, Write};
use postcard::experimental::max_size::MaxSize;
use rmk_types::constants::RYNK_BUFFER_SIZE;
use rmk_types::protocol::rynk::{
    Cmd, Deframer, RYNK_HEADER_SIZE, RynkError, RynkMessage, command, encode_frame, max_wire_size,
};
#[cfg(all(feature = "split", any(not(feature = "_no_usb"), test)))]
use rmk_types::protocol::rynk::{DeviceCapabilities, RYNK_MAX_PAYLOAD_SIZE};

use self::handlers::{serve, serve_bulk};
use self::topics::TopicSubscribers;
use super::context::KeyboardContext;
use super::lock::{HostLock, UnlockKeyState};
use crate::config::{DeviceConfig, LockConfig, RmkConfig};
use crate::keymap::KeyMap;

/// Unlock attempts live long enough for BLE WebHID round trips.
const RYNK_UNLOCK_WINDOW: embassy_time::Duration = embassy_time::Duration::from_millis(500);

/// Transport-agnostic Rynk service.
pub struct RynkService<'a> {
    ctx: KeyboardContext<'a>,
    /// Opaque physical-layout blob served by `GetLayout`.
    layout_blob: &'static [u8],
    /// Device identity served by `GetDeviceInfo`.
    device: DeviceConfig<'static>,
    /// Shared policy for protected operations and unlock attempts.
    lock_config: LockConfig,
}

impl<'a> RynkService<'a> {
    pub fn new(keymap: &'a KeyMap<'a>, config: &RmkConfig<'static>) -> Self {
        Self {
            ctx: KeyboardContext::new(keymap),
            layout_blob: config.layout_blob,
            device: config.device_config.clone(),
            lock_config: config.lock_config,
        }
    }

    /// Whether `cmd` needs a storage write to persist its effect.
    fn needs_storage_write(cmd: Cmd) -> bool {
        matches!(
            cmd,
            Cmd::SetKeyAction
                | Cmd::SetDefaultLayer
                | Cmd::SetEncoderAction
                | Cmd::SetMacro
                | Cmd::SetCombo
                | Cmd::SetMorse
                | Cmd::SetFork
                | Cmd::SetBehaviorConfig
                | Cmd::SetKeymapBulk
                | Cmd::SetComboBulk
                | Cmd::SetMorseBulk
        )
    }

    /// Whether `cmd` needs an unlocked connection.
    fn requires_unlock(&self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::BootloaderJump | Cmd::StorageReset | Cmd::GetMatrixState => true,
            // Deleting or hiding a bond opens a re-pair hijack window; BLE-only commands.
            #[cfg(feature = "_ble")]
            Cmd::ClearBleProfile | Cmd::DisconnectBleProfile => true,
            _ => Self::needs_storage_write(cmd) && self.lock_config.write_requires_unlock,
        }
    }

    /// Serve one inbound message: on success the reply frame replaces the
    /// payload in place; on error the caller answers with the error envelope.
    async fn dispatch(&self, locker: &HostLock<'_>, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let cmd = msg.header().cmd;
        if self.requires_unlock(cmd) && !locker.is_unlocked() {
            return Err(RynkError::Locked);
        }

        if let Some(res) = dispatch_common(&self.device, self.layout_blob, locker, msg).await {
            return res;
        }
        let ctx = &self.ctx;
        match cmd {
            Cmd::GetCapabilities => serve::<command::GetCapabilities, _>(ctx, msg).await,
            Cmd::StorageReset => serve::<command::StorageReset, _>(ctx, msg).await,
            Cmd::GetKeyAction => serve::<command::GetKeyAction, _>(ctx, msg).await,
            Cmd::SetKeyAction => serve::<command::SetKeyAction, _>(ctx, msg).await,
            Cmd::GetDefaultLayer => serve::<command::GetDefaultLayer, _>(ctx, msg).await,
            Cmd::SetDefaultLayer => serve::<command::SetDefaultLayer, _>(ctx, msg).await,
            Cmd::GetEncoderAction => serve::<command::GetEncoderAction, _>(ctx, msg).await,
            Cmd::SetEncoderAction => serve::<command::SetEncoderAction, _>(ctx, msg).await,
            Cmd::GetKeymapBulk => serve_bulk::<command::GetKeymapBulk, _>(ctx, msg).await,
            Cmd::SetKeymapBulk => serve_bulk::<command::SetKeymapBulk, _>(ctx, msg).await,

            Cmd::GetMacro => serve::<command::GetMacro, _>(ctx, msg).await,
            Cmd::SetMacro => serve::<command::SetMacro, _>(ctx, msg).await,

            Cmd::GetCombo => serve::<command::GetCombo, _>(ctx, msg).await,
            Cmd::SetCombo => serve::<command::SetCombo, _>(ctx, msg).await,
            Cmd::GetComboBulk => serve_bulk::<command::GetComboBulk, _>(ctx, msg).await,
            Cmd::SetComboBulk => serve_bulk::<command::SetComboBulk, _>(ctx, msg).await,
            Cmd::GetMorse => serve::<command::GetMorse, _>(ctx, msg).await,
            Cmd::SetMorse => serve::<command::SetMorse, _>(ctx, msg).await,
            Cmd::GetMorseBulk => serve_bulk::<command::GetMorseBulk, _>(ctx, msg).await,
            Cmd::SetMorseBulk => serve_bulk::<command::SetMorseBulk, _>(ctx, msg).await,

            Cmd::GetFork => serve::<command::GetFork, _>(ctx, msg).await,
            Cmd::SetFork => serve::<command::SetFork, _>(ctx, msg).await,

            Cmd::GetBehaviorConfig => serve::<command::GetBehaviorConfig, _>(ctx, msg).await,
            Cmd::SetBehaviorConfig => serve::<command::SetBehaviorConfig, _>(ctx, msg).await,

            Cmd::GetConnectionType => serve::<command::GetConnectionType, _>(ctx, msg).await,
            Cmd::GetConnectionStatus => serve::<command::GetConnectionStatus, _>(ctx, msg).await,
            #[cfg(feature = "_ble")]
            Cmd::SwitchBleProfile => serve::<command::SwitchBleProfile, _>(ctx, msg).await,
            #[cfg(feature = "_ble")]
            Cmd::ClearBleProfile => serve::<command::ClearBleProfile, _>(ctx, msg).await,
            #[cfg(feature = "_ble")]
            Cmd::DisconnectBleProfile => serve::<command::DisconnectBleProfile, _>(ctx, msg).await,

            Cmd::GetCurrentLayer => serve::<command::GetCurrentLayer, _>(ctx, msg).await,
            Cmd::GetMatrixState => serve::<command::GetMatrixState, _>(ctx, msg).await,
            Cmd::GetBatteryStatus => serve::<command::GetBatteryStatus, _>(ctx, msg).await,
            #[cfg(feature = "split")]
            Cmd::GetPeripheralStatus => serve::<command::GetPeripheralStatus, _>(ctx, msg).await,
            Cmd::GetWpm => serve::<command::GetWpm, _>(ctx, msg).await,
            Cmd::GetSleepState => serve::<command::GetSleepState, _>(ctx, msg).await,
            Cmd::GetLedIndicator => serve::<command::GetLedIndicator, _>(ctx, msg).await,

            _ => Err(RynkError::UnknownCmd),
        }
    }

    /// Serve requests and topic updates until the connection ends.
    pub async fn run<R: Read, T: Write>(&self, rx: &mut R, tx: &mut T) {
        let mut buf = [0u8; RYNK_BUFFER_SIZE];
        let mut handshaked = false;
        let locker = HostLock::new(
            self.lock_config.unlock_keys,
            self.ctx.keymap,
            self.lock_config.insecure,
            RYNK_UNLOCK_WINDOW,
        );
        let mut topics = TopicSubscribers::new();
        let mut df = Deframer::new();

        loop {
            // Serve all frames already in the buffer.
            // Because the input/output shares a same buffer, while a frame is
            // being served, the pipelined tail behind it is parked at the end
            // of the buffer, so back-to-back requests all get answers.
            while let Some(req_len) = df.next(&mut buf) {
                let parked = df.park_pending(&mut buf);
                let reply_capacity = buf.len() - parked;
                let mut msg = RynkMessage::from_decoded(&mut buf[..reply_capacity], req_len);
                let cmd = msg.header().cmd;
                if cmd.is_topic() {
                    // Hosts never send topic-range cmds; drop without a reply.
                    warn!("Rynk: dropping topic-range request {:?}", cmd);
                } else {
                    let result = self.dispatch(&locker, &mut msg).await;
                    let Ok(served) = write_reply(result, &msg, tx).await else {
                        return;
                    };
                    handshaked |= served && cmd == Cmd::GetCapabilities;
                }
                df.unpark_pending(&mut buf, parked);
            }

            // A half-received frame must be finished first.
            // If the buffer is empty, race a read against the next topic.
            if df.has_pending() {
                match rx.read(df.tail(&mut buf)).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => df.commit(n),
                }
            } else {
                match select(rx.read(df.tail(&mut buf)), topics.next_event()).await {
                    Either::First(Ok(0)) | Either::First(Err(_)) => return,
                    Either::First(Ok(n)) => df.commit(n),
                    Either::Second(event) => {
                        // Not handshaked yet: drain the event but don't forward it.
                        if !handshaked {
                            continue;
                        }
                        // The buffer is empty here, so encoding the topic is safe.
                        match event.encode(&mut buf) {
                            Ok(n) => {
                                if tx.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                            Err(e) => warn!("Rynk topic encode failed: {:?}", e),
                        }
                    }
                }
            }
        }
    }
}

/// Dispatch endpoints shared by full keyboards and split peripherals.
async fn dispatch_common<K: UnlockKeyState>(
    device: &DeviceConfig<'static>,
    layout_blob: &'static [u8],
    locker: &HostLock<'_, K>,
    msg: &mut RynkMessage<'_>,
) -> Option<Result<(), RynkError>> {
    let res = match msg.header().cmd {
        Cmd::GetVersion => serve::<command::GetVersion, _>(&(), msg).await,
        Cmd::GetDeviceInfo => serve::<command::GetDeviceInfo, _>(device, msg).await,
        Cmd::GetLayout => serve::<command::GetLayout, _>(&layout_blob, msg).await,
        Cmd::GetLockStatus => serve::<command::GetLockStatus, _>(locker, msg).await,
        Cmd::UnlockPoll => serve::<command::UnlockPoll, _>(locker, msg).await,
        Cmd::Lock => serve::<command::Lock, _>(locker, msg).await,
        Cmd::Reboot => serve::<command::Reboot, _>(&(), msg).await,
        Cmd::BootloaderJump => serve::<command::BootloaderJump, _>(&(), msg).await,
        _ => return None,
    };
    Some(res)
}

/// Write one reply. A protocol rejection keeps the session open and returns `false`.
async fn write_reply<W: Write>(
    result: Result<(), RynkError>,
    msg: &RynkMessage<'_>,
    tx: &mut W,
) -> Result<bool, W::Error> {
    match result {
        Ok(()) => {
            tx.write_all(msg.frame()).await?;
            Ok(true)
        }
        Err(error) => {
            // Pipelined frames can leave too little room for the reply.
            let error = if msg.capacity() < RYNK_BUFFER_SIZE && error == RynkError::Internal {
                RynkError::Busy
            } else {
                error
            };
            let mut frame =
                [0u8; max_wire_size(RYNK_HEADER_SIZE + <Result<(), RynkError> as MaxSize>::POSTCARD_MAX_SIZE)];
            let len = encode_frame(&mut frame, msg.header(), &Err::<(), RynkError>(error)).unwrap_or(0);
            tx.write_all(&frame[..len]).await?;
            Ok(false)
        }
    }
}

/// Update-only Rynk service for a split peripheral without a keymap or topics.
#[cfg(all(feature = "split", any(not(feature = "_no_usb"), test)))]
pub(crate) struct PeripheralRynkService<'a> {
    keys: &'a crate::host::peripheral::PeripheralMatrix,
    device: DeviceConfig<'static>,
    lock_config: LockConfig,
}

#[cfg(all(feature = "split", any(not(feature = "_no_usb"), test)))]
impl<'a> PeripheralRynkService<'a> {
    pub(crate) fn new(
        keys: &'a crate::host::peripheral::PeripheralMatrix,
        device: DeviceConfig<'static>,
        lock_config: LockConfig,
    ) -> Self {
        Self {
            keys,
            device,
            lock_config,
        }
    }

    async fn dispatch(
        &self,
        locker: &HostLock<'_, crate::host::peripheral::PeripheralMatrix>,
        msg: &mut RynkMessage<'_>,
    ) -> Result<(), RynkError> {
        let cmd = msg.header().cmd;
        if cmd == Cmd::BootloaderJump && !locker.is_unlocked() {
            return Err(RynkError::Locked);
        }
        if let Some(res) = dispatch_common(&self.device, rmk_types::constants::LAYOUT_BLOB, locker, msg).await {
            return res;
        }
        match cmd {
            Cmd::GetCapabilities => {
                msg.decode_request::<()>()?;
                msg.encode_response(&DeviceCapabilities {
                    is_split: true,
                    max_payload_size: RYNK_MAX_PAYLOAD_SIZE as u16,
                    ..Default::default()
                })
            }
            _ => Err(RynkError::UnknownCmd),
        }
    }

    pub(crate) async fn run<R: Read, T: Write>(&self, rx: &mut R, tx: &mut T) {
        let mut buf = [0u8; RYNK_BUFFER_SIZE];
        let locker = HostLock::new(
            self.lock_config.unlock_keys,
            self.keys,
            self.lock_config.insecure,
            RYNK_UNLOCK_WINDOW,
        );
        let mut df = Deframer::new();

        loop {
            while let Some(req_len) = df.next(&mut buf) {
                let parked = df.park_pending(&mut buf);
                let reply_capacity = buf.len() - parked;
                let mut msg = RynkMessage::from_decoded(&mut buf[..reply_capacity], req_len);
                if msg.header().cmd.is_topic() {
                    warn!("Rynk: dropping topic-range request {:?}", msg.header().cmd);
                } else {
                    let result = self.dispatch(&locker, &mut msg).await;
                    if write_reply(result, &msg, tx).await.is_err() {
                        return;
                    }
                }
                df.unpark_pending(&mut buf, parked);
            }

            match rx.read(df.tail(&mut buf)).await {
                Ok(0) | Err(_) => return,
                Ok(n) => df.commit(n),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use alloc::collections::VecDeque;
    use alloc::vec;
    use alloc::vec::Vec;

    use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
    use rmk_types::action::KeyAction;
    use rmk_types::protocol::rynk::{
        DeviceInfo, LockStatus, MatrixState, ProtocolVersion, RYNK_HEADER_SIZE, RynkHeader, encode_frame,
    };

    use super::*;
    use crate::config::{BehaviorConfig, PositionalConfig, RmkConfig, build_serial_number};
    use crate::event::KeyboardEvent;
    use crate::keymap::{KeyMap, KeymapData};
    use crate::test_support::test_block_on as block_on;

    /// Returns each item in `chunks` as a separate `read` call, with partial
    /// buffers handled by draining bytes from the head of the front chunk.
    /// Yields `Ok(0)` (EOF) once all chunks are drained.
    struct ChunkRead {
        chunks: VecDeque<Vec<u8>>,
    }

    impl ErrorType for ChunkRead {
        type Error = ErrorKind;
    }

    impl Read for ChunkRead {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let Some(chunk) = self.chunks.front_mut() else {
                return Ok(0);
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            chunk.drain(..n);
            if chunk.is_empty() {
                self.chunks.pop_front();
            }
            Ok(n)
        }
    }

    /// Captures every byte handed to `write` into a `Vec` for later assertion.
    struct VecWrite {
        captured: Vec<u8>,
    }

    impl ErrorType for VecWrite {
        type Error = ErrorKind;
    }

    impl Write for VecWrite {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.captured.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// A COBS request frame with an empty payload, as a host sends it.
    fn req(cmd_raw: u16, seq: u8) -> Vec<u8> {
        req_with(cmd_raw, seq, &())
    }

    /// A COBS request frame carrying `payload`, as a host sends it.
    fn req_with<T: serde::Serialize>(cmd_raw: u16, seq: u8, payload: &T) -> Vec<u8> {
        let mut buf = [0u8; 64];
        let n = encode_frame(
            &mut buf,
            RynkHeader {
                cmd: Cmd::from_raw(cmd_raw),
                seq,
            },
            payload,
        )
        .unwrap();
        buf[..n].to_vec()
    }

    /// Decode a captured response stream into `(cmd, seq, decoded payload)` per
    /// frame, using the production Deframer.
    fn decode_frames(buf: &[u8]) -> Vec<(u16, u8, Vec<u8>)> {
        let mut work = buf.to_vec();
        let mut df = Deframer::new();
        df.commit(work.len());
        let mut out = Vec::new();
        while let Some(frame_len) = df.next(&mut work) {
            let frame = &work[..frame_len];
            out.push((
                u16::from_le_bytes([frame[0], frame[1]]),
                frame[2],
                frame[RYNK_HEADER_SIZE..].to_vec(),
            ));
        }
        out
    }

    #[test]
    fn device_info_reports_each_configured_serial() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));

        for (serial_number, expected) in [
            (build_serial_number("vial:f64c2b3c;board-1"), "rynk:board-1"),
            (build_serial_number(&[0x01, 0x23, 0xab]), "rynk:0123ab"),
        ] {
            let config = RmkConfig {
                device_config: DeviceConfig {
                    serial_number,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert_eq!(config.device_config.serial_number, expected);
            let service = RynkService::new(&keymap, &config);
            let mut rx = ChunkRead {
                chunks: VecDeque::from([req(Cmd::GetDeviceInfo.raw(), 0)]),
            };
            let mut tx = VecWrite { captured: Vec::new() };
            block_on(service.run(&mut rx, &mut tx));

            let frames = decode_frames(&tx.captured);
            assert_eq!(frames.len(), 1);
            let info = postcard::from_bytes::<Result<DeviceInfo, RynkError>>(&frames[0].2)
                .unwrap()
                .unwrap();
            assert_eq!(info.serial_number, config.device_config.serial_number);
        }
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn a_failed_profile_reply_leaves_the_action_queued() {
        use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data = KeymapData::<1, 1, 1, 0>::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig {
            lock_config: LockConfig {
                insecure: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let service = RynkService::new(&keymap, &config);

        for cmd in [Cmd::SwitchBleProfile, Cmd::ClearBleProfile, Cmd::DisconnectBleProfile] {
            let request = req_with(cmd.raw(), 1, &0u8);
            block_on(service.run(&mut request.as_slice(), &mut [].as_mut_slice()));

            let mut tx = VecWrite { captured: Vec::new() };
            block_on(service.run(&mut request.as_slice(), &mut tx));
            assert_eq!(tx.captured, req_with(cmd.raw(), 1, &Err::<(), _>(RynkError::NotReady)));
            assert!(matches!(
                (cmd, BLE_PROFILE_CHANNEL.try_receive()),
                (Cmd::SwitchBleProfile, Ok(BleProfileAction::Switch(0)))
                    | (Cmd::ClearBleProfile, Ok(BleProfileAction::ClearBond(Some(0))))
                    | (Cmd::DisconnectBleProfile, Ok(BleProfileAction::Disconnect(0)))
            ));
        }
    }

    /// Session-scoped lock state: unlocking a session allows protected commands
    /// in that session, while a fresh session starts locked again.
    #[test]
    fn a_new_session_starts_locked_again() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<2, 2> = PositionalConfig::default();
        let mut data: KeymapData<2, 2, 1, 0> =
            KeymapData::new([[[KeyAction::No, KeyAction::No], [KeyAction::No, KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));

        const UNLOCK_KEYS: &[(u8, u8)] = &[(0, 0)];
        let config = RmkConfig {
            lock_config: LockConfig {
                unlock_keys: UNLOCK_KEYS,
                insecure: false,
                write_requires_unlock: false,
            },
            ..Default::default()
        };
        let service = RynkService::new(&keymap, &config);

        // Hold the challenge key throughout, so only the session boundary can
        // account for the second session being locked.
        keymap.update_matrix_state(&KeyboardEvent::key(0, 0, true));

        let mut chunks = VecDeque::new();
        chunks.push_back(req(Cmd::UnlockPoll.raw(), 0));
        chunks.push_back(req(Cmd::GetMatrixState.raw(), 1));
        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };
        block_on(service.run(&mut rx, &mut tx));

        let resp = decode_frames(&tx.captured);
        assert!(
            postcard::from_bytes::<Result<MatrixState, RynkError>>(&resp[1].2)
                .unwrap()
                .is_ok(),
            "gated command served once unlocked"
        );

        let mut chunks2 = VecDeque::new();
        chunks2.push_back(req(Cmd::GetMatrixState.raw(), 0));
        let mut rx2 = ChunkRead { chunks: chunks2 };
        let mut tx2 = VecWrite { captured: Vec::new() };
        block_on(service.run(&mut rx2, &mut tx2));

        let resp2 = decode_frames(&tx2.captured);
        assert_eq!(resp2.len(), 1);
        assert_eq!(
            postcard::from_bytes::<Result<MatrixState, RynkError>>(&resp2[0].2).unwrap(),
            Err(RynkError::Locked),
            "a fresh session has independent locked state"
        );
    }

    #[test]
    fn sessions_authorize_independently() {
        use embassy_futures::join::join;

        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<2, 2> = PositionalConfig::default();
        let mut data: KeymapData<2, 2, 1, 0> =
            KeymapData::new([[[KeyAction::No, KeyAction::No], [KeyAction::No, KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));

        const UNLOCK_KEYS: &[(u8, u8)] = &[(0, 0)];
        let mut config = RmkConfig::default();
        config.lock_config.unlock_keys = UNLOCK_KEYS;
        let service = RynkService::new(&keymap, &config);
        keymap.update_matrix_state(&KeyboardEvent::key(0, 0, true));

        let mut chunks_a = VecDeque::new();
        chunks_a.push_back(req(Cmd::UnlockPoll.raw(), 0x11));
        chunks_a.push_back(req(Cmd::GetLockStatus.raw(), 0x12));
        chunks_a.push_back(req(Cmd::Lock.raw(), 0x13));
        chunks_a.push_back(req(Cmd::GetMatrixState.raw(), 0x14));
        let mut rx_a = ChunkRead { chunks: chunks_a };
        let mut tx_a = VecWrite { captured: Vec::new() };

        let mut chunks_b = VecDeque::new();
        chunks_b.push_back(req(Cmd::GetLockStatus.raw(), 0x21));
        chunks_b.push_back(req(Cmd::UnlockPoll.raw(), 0x22));
        chunks_b.push_back(req(Cmd::GetMatrixState.raw(), 0x23));
        let mut rx_b = ChunkRead { chunks: chunks_b };
        let mut tx_b = VecWrite { captured: Vec::new() };

        block_on(join(
            service.run(&mut rx_a, &mut tx_a),
            service.run(&mut rx_b, &mut tx_b),
        ));

        let responses_a = decode_frames(&tx_a.captured);
        assert_eq!(responses_a.len(), 4);
        let unlocked_a = postcard::from_bytes::<Result<LockStatus, RynkError>>(&responses_a[0].2)
            .unwrap()
            .unwrap();
        assert!(!unlocked_a.locked);
        let status_a = postcard::from_bytes::<Result<LockStatus, RynkError>>(&responses_a[1].2)
            .unwrap()
            .unwrap();
        assert!(!status_a.locked);
        assert_eq!(
            postcard::from_bytes::<Result<(), RynkError>>(&responses_a[2].2).unwrap(),
            Ok(())
        );
        assert_eq!(
            postcard::from_bytes::<Result<MatrixState, RynkError>>(&responses_a[3].2).unwrap(),
            Err(RynkError::Locked),
        );

        let responses_b = decode_frames(&tx_b.captured);
        assert_eq!(responses_b.len(), 3);
        let locked_b = postcard::from_bytes::<Result<LockStatus, RynkError>>(&responses_b[0].2)
            .unwrap()
            .unwrap();
        assert!(locked_b.locked, "session A does not unlock session B");
        let unlocked_b = postcard::from_bytes::<Result<LockStatus, RynkError>>(&responses_b[1].2)
            .unwrap()
            .unwrap();
        assert!(!unlocked_b.locked);
        assert!(
            postcard::from_bytes::<Result<MatrixState, RynkError>>(&responses_b[2].2)
                .unwrap()
                .is_ok(),
            "locking session A does not relock session B"
        );
    }

    #[cfg(feature = "split")]
    #[test]
    fn peripheral_unlock_gates_bootloader_and_resets_per_session() {
        use core::sync::atomic::Ordering;

        let keys = crate::host::peripheral::tests::scanned_matrix();
        let lock_config = LockConfig {
            unlock_keys: &[(2, 3)],
            ..Default::default()
        };
        let peripheral = PeripheralRynkService::new(&keys, DeviceConfig::default(), lock_config);

        let before = crate::boot::BOOTLOADER_JUMPS.load(Ordering::Relaxed);
        let mut rx = ChunkRead {
            chunks: [
                Cmd::GetCapabilities,
                Cmd::GetMatrixState,
                Cmd::BootloaderJump,
                Cmd::UnlockPoll,
                Cmd::BootloaderJump,
                Cmd::Lock,
                Cmd::BootloaderJump,
            ]
            .into_iter()
            .map(|cmd| req(cmd.raw(), 0))
            .collect(),
        };
        let mut tx = VecWrite { captured: Vec::new() };
        block_on(peripheral.run(&mut rx, &mut tx));

        let replies = decode_frames(&tx.captured);
        let caps = postcard::from_bytes::<Result<DeviceCapabilities, RynkError>>(&replies[0].2)
            .unwrap()
            .unwrap();
        assert!(caps.is_split && caps.num_layers == 0);
        assert_eq!(
            postcard::from_bytes::<Result<MatrixState, RynkError>>(&replies[1].2).unwrap(),
            Err(RynkError::UnknownCmd)
        );
        assert_eq!(
            postcard::from_bytes::<Result<(), RynkError>>(&replies[2].2).unwrap(),
            Err(RynkError::Locked)
        );
        assert!(
            !postcard::from_bytes::<Result<LockStatus, RynkError>>(&replies[3].2)
                .unwrap()
                .unwrap()
                .locked
        );
        assert_eq!(
            postcard::from_bytes::<Result<(), RynkError>>(&replies[4].2).unwrap(),
            Ok(())
        );
        assert_eq!(
            postcard::from_bytes::<Result<(), RynkError>>(&replies[6].2).unwrap(),
            Err(RynkError::Locked)
        );
        assert_eq!(crate::boot::BOOTLOADER_JUMPS.load(Ordering::Relaxed), before + 1);

        // Unlocking in one session does not persist into the next session.
        let mut rx = ChunkRead {
            chunks: [Cmd::UnlockPoll].into_iter().map(|cmd| req(cmd.raw(), 0)).collect(),
        };
        let mut tx = VecWrite { captured: Vec::new() };
        block_on(peripheral.run(&mut rx, &mut tx));

        let mut rx2 = ChunkRead {
            chunks: [Cmd::BootloaderJump].into_iter().map(|cmd| req(cmd.raw(), 0)).collect(),
        };
        let mut tx2 = VecWrite { captured: Vec::new() };
        block_on(peripheral.run(&mut rx2, &mut tx2));
        let replies2 = decode_frames(&tx2.captured);
        assert_eq!(
            postcard::from_bytes::<Result<(), RynkError>>(&replies2[0].2).unwrap(),
            Err(RynkError::Locked)
        );
    }

    /// A read carrying more than one frame serves them all, in order: the
    /// pipelined tail is parked out of each reply's way, never dropped.
    #[test]
    fn run_session_serves_every_frame_of_a_coalesced_read() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        let mut combined = req(Cmd::GetVersion.raw(), 0);
        combined.extend_from_slice(&req(Cmd::GetVersion.raw(), 1));

        let mut chunks = VecDeque::new();
        chunks.push_back(combined);

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 2, "both coalesced frames are served");
        for (i, frame) in resp.iter().enumerate() {
            assert_eq!(frame.1, i as u8, "replies follow arrival order");
            assert_eq!(
                postcard::from_bytes::<Result<ProtocolVersion, RynkError>>(&frame.2).unwrap(),
                Ok(ProtocolVersion::CURRENT),
            );
        }
    }

    /// A frame split across reads survives the reply served before it completes.
    #[test]
    fn run_session_completes_a_partial_frame_after_serving() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        let second = req(Cmd::GetVersion.raw(), 1);
        let split = second.len() / 2;
        let mut chunk1 = req(Cmd::GetVersion.raw(), 0);
        chunk1.extend_from_slice(&second[..split]);

        let mut chunks = VecDeque::new();
        chunks.push_back(chunk1);
        chunks.push_back(second[split..].to_vec());

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 2, "the split frame completes and is served");
        assert_eq!(resp[0].1, 0);
        assert_eq!(resp[1].1, 1);
    }

    /// A bulk page shrinks to the reply window left beside a parked tail
    /// instead of failing, and stays non-empty.
    #[test]
    fn run_session_shrinks_a_bulk_page_beside_a_parked_tail() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<8, 8> = PositionalConfig::default();
        let mut data: KeymapData<8, 8, 1, 0> = KeymapData::new([[[KeyAction::No; 8]; 8]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        // A bulk read followed by 450 delimiter-less bytes (a huge partial
        // frame) in one read: the parked tail squeezes the reply window.
        let mut chunk = req_with(Cmd::GetKeymapBulk.raw(), 0, &[0u8, 0, 0]);
        let tail = vec![0xEEu8; 450];
        let reply_capacity = RYNK_BUFFER_SIZE - tail.len();
        chunk.extend_from_slice(&tail);
        let mut chunks = VecDeque::new();
        chunks.push_back(chunk);

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let expected = rmk_types::protocol::rynk::bulk_key_capacity(reply_capacity);
        assert!(
            0 < expected && expected < rmk_types::protocol::rynk::MAX_BULK_KEYS,
            "premise: the squeezed window holds a smaller, non-empty page"
        );
        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 1);
        let page = postcard::from_bytes::<Result<heapless::Vec<KeyAction, 64>, RynkError>>(&resp[0].2)
            .unwrap()
            .unwrap();
        assert_eq!(page.len(), expected, "page sized to the actual window");
    }

    /// When the parked tail leaves no room for even the reply, the request is
    /// still answered — with `Busy`, built outside the squeezed window.
    #[test]
    fn run_session_answers_busy_when_the_reply_cannot_fit() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        // Fill the whole buffer: a 5-byte GetVersion plus delimiter-less bytes.
        // The parked tail leaves a window too small even for the version reply.
        let mut chunk = req(Cmd::GetVersion.raw(), 9);
        chunk.extend_from_slice(&vec![0xEEu8; RYNK_BUFFER_SIZE - chunk.len()]);
        let mut chunks = VecDeque::new();
        chunks.push_back(chunk);

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 1, "the request is answered despite the squeeze");
        assert_eq!(resp[0].1, 9, "seq echo");
        assert_eq!(
            postcard::from_bytes::<Result<ProtocolVersion, RynkError>>(&resp[0].2).unwrap(),
            Err(RynkError::Busy),
        );
    }
}
