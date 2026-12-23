use byteorder::{BigEndian, ByteOrder, LittleEndian};
use embassy_time::Instant;
use embedded_io_async::{Read, Write};
use rmk_types::protocol::vial::{VIA_FIRMWARE_VERSION, VIA_PROTOCOL_VERSION, ViaCommand, ViaKeyboardInfo};
#[cfg(all(feature = "host_lock", feature = "split", any(not(feature = "_no_usb"), test)))]
use rmk_types::protocol::vial::{VialCommand, VialDynamic};
use vial::process_vial;

use crate::config::via_keycode::{from_via_keycode, to_via_keycode};
use crate::config::{RmkConfig, VialConfig};
use crate::hid::ViaReport;
use crate::host::context::KeyboardContext;
use crate::keymap::KeyMap;
use crate::{MACRO_SPACE_SIZE, MAX_MACROS};

mod vial;

/// Operation requested by a VIA custom value command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VialCustomCommand {
    Set,
    Get,
    Save,
}

/// A board's synchronous custom value handler.
///
/// Buffers contain the report payload after the command byte. Return true
/// to supply a reply or false to preserve the default unhandled behavior.
pub type VialCustomHandler = fn(VialCustomCommand, &[u8], &mut [u8]) -> bool;

pub struct VialService<'a> {
    ctx: KeyboardContext<'a>,
    vial_config: VialConfig<'static>,
    custom_handler: Option<VialCustomHandler>,
}

impl<'a> VialService<'a> {
    pub fn new(keymap: &'a KeyMap<'a>, config: &RmkConfig<'static>) -> Self {
        Self {
            ctx: KeyboardContext::new(keymap),
            vial_config: config.vial_config,
            custom_handler: None,
        }
    }

    /// Attach a board-specific handler for custom value commands.
    pub fn with_custom_handler(mut self, handler: VialCustomHandler) -> Self {
        self.custom_handler = Some(handler);
        self
    }

    async fn process_via_packet(
        &self,
        report: &mut ViaReport,
        #[cfg(feature = "host_lock")] locker: &crate::host::lock::HostLock<'_>,
    ) {
        let command = report.output_data[0].into();
        let ctx = &self.ctx;

        // Caller pre-fills `input_data` from `output_data`, so individual arms
        // only need to overwrite the bytes they actually change.
        match command {
            ViaCommand::GetProtocolVersion => {
                BigEndian::write_u16(&mut report.input_data[1..3], VIA_PROTOCOL_VERSION);
            }
            ViaCommand::BootloaderJump =>
            {
                #[cfg(feature = "host_lock")]
                if !locker.is_unlocked() {
                    report.input_data[0] = ViaCommand::Unhandled as u8;
                }
            }
            ViaCommand::Vial => {
                process_vial(
                    report,
                    &self.vial_config,
                    #[cfg(feature = "host_lock")]
                    locker,
                    ctx,
                )
                .await;
            }
            ViaCommand::GetKeyboardValue => {
                // Check the second u8
                match report.output_data[1].try_into() {
                    Ok(v) => match v {
                        ViaKeyboardInfo::Uptime => {
                            let value = Instant::now().as_millis() as u32;
                            BigEndian::write_u32(&mut report.input_data[2..6], value);
                        }
                        ViaKeyboardInfo::LayoutOptions => {
                            let layout_option = ctx.layout_options();
                            BigEndian::write_u32(&mut report.input_data[2..6], layout_option);
                        }
                        #[cfg(not(feature = "host_lock"))]
                        ViaKeyboardInfo::SwitchMatrixState => {
                            error!("It is not secure to use matrix tester without vial lock");
                        }
                        #[cfg(feature = "host_lock")]
                        ViaKeyboardInfo::SwitchMatrixState if locker.is_unlocked() => {
                            let bitmap = &mut report.input_data[2..];
                            ctx.read_matrix_state(bitmap);
                            // Vial wants each row's bytes big-endian (QMK matrix_row_t order).
                            let (rows, cols, _) = ctx.keymap_dimensions();
                            let row_len = cols.div_ceil(8);
                            if row_len > 1 {
                                let len = (rows * row_len).min(bitmap.len());
                                for row in bitmap[..len].chunks_mut(row_len) {
                                    row.reverse();
                                }
                            }
                        }
                        ViaKeyboardInfo::FirmwareVersion => {
                            BigEndian::write_u32(&mut report.input_data[2..6], VIA_FIRMWARE_VERSION);
                        }
                        _ => (),
                    },
                    Err(e) => error!("Invalid subcommand: {} of GetKeyboardValue", e),
                }
            }
            ViaCommand::SetKeyboardValue => {
                // Check the second u8
                match report.output_data[1].try_into() {
                    Ok(v) => match v {
                        ViaKeyboardInfo::LayoutOptions => {
                            let layout_option = BigEndian::read_u32(&report.output_data[2..6]);
                            let _ = ctx.set_layout_options(layout_option).await;
                        }
                        ViaKeyboardInfo::DeviceIndication => {
                            let _device_indication = report.output_data[2];
                            warn!("SetKeyboardValue - DeviceIndication")
                        }
                        _ => (),
                    },
                    Err(e) => error!("Invalid subcommand: {} of GetKeyboardValue", e),
                }
            }
            ViaCommand::DynamicKeymapGetKeyCode => {
                let layer = report.output_data[1];
                let row = report.output_data[2];
                let col = report.output_data[3];
                let action = ctx.get_action(layer, row, col);
                let keycode = to_via_keycode(action);
                info!("Getting keycode: {:02X} at ({},{}), layer {}", keycode, row, col, layer);
                BigEndian::write_u16(&mut report.input_data[4..6], keycode);
            }
            ViaCommand::DynamicKeymapSetKeyCode => {
                let layer = report.output_data[1];
                let row = report.output_data[2];
                let col = report.output_data[3];
                let keycode = BigEndian::read_u16(&report.output_data[4..6]);
                let action = from_via_keycode(keycode);
                info!(
                    "Setting keycode: 0x{:02X} at ({},{}), layer {} as {:?}",
                    keycode, row, col, layer, action
                );
                let _ = ctx.set_action(layer, row, col, action).await;
            }
            ViaCommand::DynamicKeymapReset => {
                warn!("Dynamic keymap reset -- not supported")
            }
            ViaCommand::CustomSetValue | ViaCommand::CustomGetValue | ViaCommand::CustomSave => {
                let operation = match command {
                    ViaCommand::CustomSetValue => VialCustomCommand::Set,
                    ViaCommand::CustomGetValue => VialCustomCommand::Get,
                    _ => VialCustomCommand::Save,
                };
                if let Some(handler) = self.custom_handler {
                    let mut reply = report.input_data;
                    if handler(operation, &report.output_data[1..], &mut reply[1..]) {
                        report.input_data = reply;
                        return;
                    }
                }
                warn!("Custom value command not supported");
            }
            ViaCommand::EepromReset => {
                warn!("Resetting storage..");
                ctx.reset_storage().await;
            }
            ViaCommand::DynamicKeymapMacroGetCount => {
                report.input_data[1] = MAX_MACROS as u8;
            }
            ViaCommand::DynamicKeymapMacroGetBufferSize => {
                BigEndian::write_u16(&mut report.input_data[1..3], MACRO_SPACE_SIZE as u16);
            }
            ViaCommand::DynamicKeymapMacroGetBuffer => {
                let offset = BigEndian::read_u16(&report.output_data[1..3]) as usize;
                let size = report.output_data[3] as usize;
                // The payload is `[4..4 + size]` of a 32-byte report.
                if size <= 28 {
                    let out = &mut report.input_data[4..4 + size];
                    ctx.keymap.macros(|m| {
                        let bytes = m.bytes().get(offset..).unwrap_or(&[]);
                        let n = bytes.len().min(size);
                        out[..n].copy_from_slice(&bytes[..n]);
                        out[n..].fill(0);
                    });
                } else {
                    report.input_data[0] = 0xFF;
                }
            }
            ViaCommand::DynamicKeymapMacroSetBuffer => {
                let offset = BigEndian::read_u16(&report.output_data[1..3]) as usize;
                let size = report.output_data[3] as usize;
                if size <= 28 {
                    let changed = ctx.keymap.macros(|m| m.write(offset, &report.output_data[4..4 + size]));
                    #[cfg(feature = "storage")]
                    if crate::keymap::macros::persist(ctx.keymap, changed).await.is_err() {
                        error!("Failed to save the macros");
                    }
                    #[cfg(not(feature = "storage"))]
                    if !changed.is_empty() {
                        warn!("Macros changed but not saved: there is no storage");
                    }
                } else {
                    report.input_data[0] = 0xFF;
                }
            }
            ViaCommand::DynamicKeymapMacroReset => {
                let changed = ctx.keymap.macros(|m| m.clear());
                #[cfg(feature = "storage")]
                if crate::keymap::macros::persist(ctx.keymap, changed).await.is_err() {
                    error!("Failed to save the macros");
                }
                #[cfg(not(feature = "storage"))]
                if !changed.is_empty() {
                    warn!("Macros changed but not saved: there is no storage");
                }
            }
            ViaCommand::DynamicKeymapGetLayerCount => {
                report.input_data[1] = ctx.keymap_dimensions().2 as u8;
            }
            ViaCommand::DynamicKeymapGetBuffer => {
                let offset = BigEndian::read_u16(&report.output_data[1..3]);
                // size <= 28
                let size = report.output_data[3];
                debug!("Getting keymap buffer, offset: {}, size: {}", offset, size);
                let mut idx = 4;
                let start = (offset / 2) as usize;
                let count = (size / 2) as usize;
                for i in 0..count {
                    let a = ctx.get_action_flat(start + i);
                    let kc = to_via_keycode(a);
                    BigEndian::write_u16(&mut report.input_data[idx..idx + 2], kc);
                    idx += 2;
                }
            }
            ViaCommand::DynamicKeymapSetBuffer => {
                debug!("Dynamic keymap set buffer");
                let offset = BigEndian::read_u16(&report.output_data[1..3]);
                // size <= 28
                let size = report.output_data[3];
                let mut idx = 4;
                let (rows, cols, _) = ctx.keymap_dimensions();
                for i in 0..(size as usize) {
                    let via_keycode = LittleEndian::read_u16(&report.output_data[idx..idx + 2]);
                    let action = from_via_keycode(via_keycode);
                    let flat_index = offset as usize + i;
                    let (layer, in_layer) = (flat_index / (rows * cols), flat_index % (rows * cols));
                    let _ = ctx
                        .set_action(layer as u8, (in_layer / cols) as u8, (in_layer % cols) as u8, action)
                        .await;
                    idx += 2;
                }
            }
            ViaCommand::DynamicKeymapGetEncoder => {
                warn!("Keymap get encoder -- not supported");
            }
            ViaCommand::DynamicKeymapSetEncoder => {
                warn!("Keymap set encoder -- not supported");
            }
            ViaCommand::Unhandled => {
                info!("Unknown cmd: {:?}", report.output_data);
                report.input_data[0] = ViaCommand::Unhandled as u8
            }
        }
    }

    /// Serve 32-byte requests until the connection ends.
    pub async fn run<R: Read, T: Write>(&self, rx: &mut R, tx: &mut T) {
        #[cfg(feature = "host_lock")]
        let locker = crate::host::lock::HostLock::new(
            self.vial_config.unlock_keys,
            self.ctx.keymap,
            self.vial_config.insecure,
            embassy_time::Duration::from_millis(100),
        );
        let mut buf = [0u8; 32];
        loop {
            if rx.read_exact(&mut buf).await.is_err() {
                return;
            }
            let mut report = ViaReport {
                input_data: buf,
                output_data: buf,
            };
            self.process_via_packet(
                &mut report,
                #[cfg(feature = "host_lock")]
                &locker,
            )
            .await;
            if !write_via_reply(&report, tx).await {
                return;
            }
        }
    }
}

/// Write a 32-byte Vial reply, delaying before bootloader reset when an
/// accepted `BootloaderJump` was sent. Returns `false` if writing failed.
async fn write_via_reply<T: Write>(report: &ViaReport, tx: &mut T) -> bool {
    let bootloader_jump =
        report.output_data[0] == ViaCommand::BootloaderJump as u8 && report.input_data[0] == report.output_data[0];
    let reply_written = tx.write_all(&report.input_data).await.is_ok();
    if bootloader_jump {
        if reply_written {
            // The HID endpoint may have only queued the reply for the host.
            embassy_time::Timer::after_millis(100).await;
        }
        crate::boot::jump_to_bootloader();
    }
    reply_written
}

/// Update-only Vial service for a split peripheral without a keymap.
#[cfg(all(feature = "host_lock", feature = "split", any(not(feature = "_no_usb"), test)))]
pub(crate) struct PeripheralVialService<'a> {
    keys: &'a crate::host::peripheral::PeripheralMatrix,
    vial_config: VialConfig<'static>,
}

#[cfg(all(feature = "host_lock", feature = "split", any(not(feature = "_no_usb"), test)))]
impl<'a> PeripheralVialService<'a> {
    pub(crate) fn new(keys: &'a crate::host::peripheral::PeripheralMatrix, vial_config: VialConfig<'static>) -> Self {
        Self { keys, vial_config }
    }

    fn process_packet(
        &self,
        report: &mut ViaReport,
        locker: &crate::host::lock::HostLock<'_, crate::host::peripheral::PeripheralMatrix>,
    ) {
        let command = report.output_data[0].into();
        match command {
            ViaCommand::GetProtocolVersion => {
                BigEndian::write_u16(&mut report.input_data[1..3], VIA_PROTOCOL_VERSION);
            }
            ViaCommand::BootloaderJump => {
                if !locker.is_unlocked() {
                    report.input_data[0] = ViaCommand::Unhandled as u8;
                }
            }
            ViaCommand::Vial => {
                if !vial::process_vial_common(report, &self.vial_config, locker) {
                    match report.output_data[1].into() {
                        VialCommand::BehaviorSettingQuery => report.input_data.fill(0xFF),
                        VialCommand::DynamicEntryOp
                            if report.output_data[2] == VialDynamic::DynamicVialGetNumberOfEntries as u8 =>
                        {
                            report.input_data.fill(0);
                        }
                        VialCommand::GetEncoder => report.input_data[..4].fill(0),
                        _ => report.input_data[0] = ViaCommand::Unhandled as u8,
                    }
                }
            }
            // Vial's editor reads layer 0 even on an update-only peripheral.
            ViaCommand::DynamicKeymapGetLayerCount => report.input_data[1] = 1,
            ViaCommand::DynamicKeymapGetKeyCode | ViaCommand::DynamicKeymapGetBuffer => {
                report.input_data[4..].fill(0);
            }
            ViaCommand::GetKeyboardValue if report.output_data[1] == ViaKeyboardInfo::LayoutOptions as u8 => {
                report.input_data[2..6].fill(0);
            }
            ViaCommand::DynamicKeymapMacroGetCount | ViaCommand::DynamicKeymapMacroGetBufferSize => {
                report.input_data[1..3].fill(0);
            }
            _ => report.input_data[0] = ViaCommand::Unhandled as u8,
        }
    }

    pub(crate) async fn run<R: Read, T: Write>(&self, rx: &mut R, tx: &mut T) {
        let locker = crate::host::lock::HostLock::new(
            self.vial_config.unlock_keys,
            self.keys,
            self.vial_config.insecure,
            embassy_time::Duration::from_millis(100),
        );
        let mut buf = [0u8; 32];
        loop {
            if rx.read_exact(&mut buf).await.is_err() {
                return;
            }
            let mut report = ViaReport {
                input_data: buf,
                output_data: buf,
            };
            self.process_packet(&mut report, &locker);
            if !write_via_reply(&report, tx).await {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use embassy_futures::block_on;
    use rmk_types::action::KeyAction;

    use super::*;
    use crate::config::{BehaviorConfig, PositionalConfig};
    use crate::keymap::{KeyMap, KeymapData};

    /// Build a minimal 1x1x1 keymap + `VialService` and run `f` against it.
    fn with_service<R>(f: impl FnOnce(&mut VialService) -> R) -> R {
        let mut data = KeymapData::new([[[KeyAction::No]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let mut service = VialService::new(&keymap, &config);
        f(&mut service)
    }

    /// These tests run no storage task, so writes that wait for one would never be
    /// answered; the stand-in answers them.
    fn process(service: &mut VialService, report: &mut ViaReport) {
        block_on(embassy_futures::select::select(
            service.run(
                &mut report.output_data.as_slice(),
                &mut report.input_data.as_mut_slice(),
            ),
            crate::test_support::drain_flash_channel(),
        ));
    }

    #[test]
    fn custom_commands_preserve_default_reply_and_dispatch_to_configured_handler() {
        fn handle(command: VialCustomCommand, request: &[u8], reply: &mut [u8]) -> bool {
            reply[0] = match command {
                VialCustomCommand::Set => 1,
                VialCustomCommand::Get => 2,
                VialCustomCommand::Save => 3,
            };
            request[0] == 0x40
        }

        with_service(|service| {
            let mut request = [0; 32];
            request[0] = 0x08;
            request[1] = 0x40;
            let mut report = ViaReport {
                input_data: request,
                output_data: request,
            };
            process(service, &mut report);
            assert_eq!(report.input_data, request);
            service.custom_handler = Some(handle);
            for (code, response) in [(0x07, 1), (0x08, 2), (0x09, 3)] {
                report.output_data[0] = code;
                report.input_data = report.output_data;
                process(service, &mut report);
                assert_eq!(report.input_data[..2], [code, response]);
            }
            report.output_data[1] = 0;
            report.input_data = report.output_data;
            process(service, &mut report);
            assert_eq!(report.input_data, report.output_data);
        });
    }

    /// A `DynamicKeymapMacroSetBuffer` (0x0F) report with `offset = 0` and the
    /// given payload `size` byte. The caller mirrors `Runnable::run` by seeding
    /// `input_data` with a copy of `output_data`.
    fn macro_set_buffer_report(size: u8) -> ViaReport {
        let mut output_data = [0u8; 32];
        output_data[0] = 0x0F; // DynamicKeymapMacroSetBuffer
        output_data[3] = size;
        ViaReport {
            input_data: output_data,
            output_data,
        }
    }

    #[cfg(all(feature = "split", feature = "host_lock"))]
    #[test]
    fn peripheral_vial_discovery_exposes_a_blank_read_only_layer() {
        let keys = crate::host::peripheral::tests::scanned_matrix();
        let service = PeripheralVialService::new(&keys, VialConfig::default());

        for (request, expected) in [
            (&[0xfe, 0x09][..], &[0xff; 32][..]),
            (&[0xfe, 0x0d, 0], &[0; 32]),
            (&[0x11], &[0x11, 1]),
            (&[0x12, 0, 2, 4], &[0x12, 0, 2, 4, 0, 0, 0, 0]),
            (&[0x04, 0, 1, 2, 1, 1], &[0x04, 0, 1, 2, 0, 0]),
            (&[0xfe, 0x03, 0, 1], &[0, 0, 0, 0]),
            (&[0x02, 0x02, 1, 1, 1, 1], &[0x02, 0x02, 0, 0, 0, 0]),
            (&[0x0c], &[0x0c, 0]),
            (&[0x0d], &[0x0d, 0, 0]),
            (&[0x05, 0, 1, 2, 0, 4], &[0xff]),
            (&[0xfe, 0x0d, 2, 1], &[0xff]),
        ] {
            let (mut input, mut reply) = ([0; 32], [0; 32]);
            input[..request.len()].copy_from_slice(request);
            block_on(service.run(&mut input.as_slice(), &mut reply.as_mut_slice()));
            assert_eq!(&reply[..expected.len()], expected, "request {request:02x?}");
        }
    }

    #[cfg(feature = "host_lock")]
    #[test]
    fn unlock_is_per_session_and_acknowledges_bootloader_before_reset() {
        use core::sync::atomic::Ordering;

        use embassy_sync::blocking_mutex::raw::NoopRawMutex;
        use embassy_sync::pipe::Pipe;

        use crate::boot::BOOTLOADER_JUMPS;
        use crate::event::KeyboardEvent;
        use crate::test_support::test_block_on;

        fn exchange<const N: usize>(
            commands: [[u8; 2]; N],
            run: impl AsyncFnOnce(&mut &[u8], &mut embassy_sync::pipe::Writer<'_, NoopRawMutex, 32>),
        ) -> [[u8; 32]; N] {
            let input = commands.map(|cmd| {
                let mut packet = [0u8; 32];
                packet[..2].copy_from_slice(&cmd);
                packet
            });
            let mut replies = [[0u8; 32]; N];
            let mut pipe = Pipe::<NoopRawMutex, 32>::new();
            let (mut reader, mut writer) = pipe.split();
            let mut expected_jumps = BOOTLOADER_JUMPS.load(Ordering::Relaxed);
            test_block_on(embassy_futures::join::join(
                async {
                    let mut slice = input.as_flattened();
                    run(&mut slice, &mut writer).await;
                },
                async {
                    for reply in &mut replies {
                        reader.read_exact(reply).await.unwrap();
                        if reply[0] == ViaCommand::BootloaderJump as u8 {
                            assert_eq!(
                                BOOTLOADER_JUMPS.load(Ordering::Relaxed),
                                expected_jumps,
                                "the bootloader reply must reach the host before resetting"
                            );
                            expected_jumps += 1;
                        }
                    }
                },
            ));
            replies
        }

        let mut data = KeymapData::new([[[KeyAction::No; 4]; 3]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<3, 4>::default();
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let mut config = RmkConfig::default();
        config.vial_config.unlock_keys = &[(2, 3)];
        let service = VialService::new(&keymap, &config);
        keymap.update_matrix_state(&KeyboardEvent::key(2, 3, true));

        let before = BOOTLOADER_JUMPS.load(Ordering::Relaxed);
        let replies = exchange(
            [
                [0x0b, 0],
                [0xfe, 7],
                [0x02, 0x03],
                [0x02, 0x03],
                [0x0b, 0],
                [0xfe, 8],
                [0x0b, 0],
                [0xfe, 5],
            ],
            async |rx, tx| service.run(rx, tx).await,
        );
        assert_eq!(replies[0][0], 0xff, "a new session starts locked");
        assert_eq!(replies[2][4], 8);
        assert_eq!(
            replies[3][4], 8,
            "matrix polling retains authorization within a session"
        );
        assert_eq!(replies[4][0], 0x0b, "unlocked session permits bootloader jump");
        assert_eq!(replies[6][0], 0xff, "explicit Lock relocks the session");
        assert_eq!(replies[7][0], 0);
        assert_eq!(BOOTLOADER_JUMPS.load(Ordering::Relaxed), before + 1);

        // Reconnecting starts locked again even while challenge keys remain held.
        let replies = exchange([[0xfe, 7]], async |rx, tx| service.run(rx, tx).await);
        assert_eq!(replies[0][2], 0);
        let replies = exchange([[0x0b, 0]], async |rx, tx| service.run(rx, tx).await);
        assert_eq!(replies[0][0], 0xff, "reconnecting starts locked again");

        #[cfg(feature = "split")]
        {
            let keys = crate::host::peripheral::tests::scanned_matrix();
            let peripheral = PeripheralVialService::new(&keys, config.vial_config);
            let before = BOOTLOADER_JUMPS.load(Ordering::Relaxed);
            let replies = exchange(
                [[0x0b, 0], [0xfe, 7], [0x0b, 0], [0xfe, 8], [0x0b, 0]],
                async |rx, tx| peripheral.run(rx, tx).await,
            );
            assert_eq!(replies[0][0], 0xff, "peripheral starts locked");
            assert_eq!(replies[2][0], 0x0b, "peripheral permits bootloader jump once unlocked");
            assert_eq!(replies[4][0], 0xff, "explicit Lock relocks the peripheral");
            assert_eq!(BOOTLOADER_JUMPS.load(Ordering::Relaxed), before + 1);

            let replies = exchange([[0x0b, 0]], async |rx, tx| peripheral.run(rx, tx).await);
            assert_eq!(replies[0][0], 0xff, "peripheral reconnect starts locked again");
        }
    }

    // `output_data` is [u8; 32], so the handler slices `output_data[4..4 + size]`.
    // size == 28 is the largest payload that fits (writes output_data[4..32]).
    #[test]
    fn macro_set_buffer_max_size_ok() {
        with_service(|service| {
            let mut report = macro_set_buffer_report(28);
            process(service, &mut report);
        });
    }

    // size == 29 slices output_data[4..33], which is out of bounds. The sibling
    // DynamicKeymapMacroGetBuffer handler already rejects size > 28 with 0xFF;
    // SetBuffer must do the same instead of panicking.
    #[test]
    fn macro_set_buffer_oversize_rejected() {
        with_service(|service| {
            let mut report = macro_set_buffer_report(29);
            process(service, &mut report);
            assert_eq!(report.input_data[0], 0xFF);
        });
    }

    /// A `GetKeyboardValue(LayoutOptions)` (0x02 0x02) or
    /// `SetKeyboardValue(LayoutOptions)` (0x03 0x02) report carrying `value`
    /// as the big-endian payload.
    fn layout_options_report(command_id: u8, value: u32) -> ViaReport {
        let mut output_data = [0u8; 32];
        output_data[0] = command_id;
        output_data[1] = 0x02; // ViaKeyboardInfo::LayoutOptions
        BigEndian::write_u32(&mut output_data[2..6], value);
        ViaReport {
            input_data: output_data,
            output_data,
        }
    }

    // GetKeyboardValue(LayoutOptions) must return the value written by
    // SetKeyboardValue(LayoutOptions) instead of a hardcoded 0, so the Vial
    // GUI shows the user's selection again after a reconnect.
    #[test]
    fn layout_options_set_then_get_roundtrip() {
        with_service(|service| {
            let mut set = layout_options_report(0x03, 0x00C0_FFEE);
            process(service, &mut set);

            let mut get = layout_options_report(0x02, 0);
            process(service, &mut get);
            assert_eq!(BigEndian::read_u32(&get.input_data[2..6]), 0x00C0_FFEE);
        });
    }
}
