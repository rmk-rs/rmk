//! System handlers — handshake, device identity, reboot, bootloader jump, storage reset.

use rmk_types::protocol::rynk::command::{
    BootloaderJump, GetCapabilities, GetDeviceInfo, GetLockStatus, GetVersion, Lock, Reboot, StorageReset, UnlockPoll,
};
use rmk_types::protocol::rynk::{
    DeviceCapabilities, DeviceInfo, FirmwareVersion, LockStatus, MAX_BULK_ITEMS, MAX_BULK_KEYS, ProtocolVersion,
    RYNK_MAX_PAYLOAD_SIZE, RynkError, StorageResetMode,
};
use rmk_types::{DEVICE_INFO_STRING_MAX_LEN, constants};

use super::super::RynkService;
use super::Handle;
use crate::host::lock::HostLock;

/// The `rmk` crate version baked into the firmware, so hosts can key
/// version-specific behavior off the library release, not the user's app.
const RMK_VERSION: FirmwareVersion = {
    const fn component(s: &str) -> u8 {
        let bytes = s.as_bytes();
        let mut i = 0;
        let mut value = 0u8;
        while i < bytes.len() {
            value = value * 10 + (bytes[i] - b'0');
            i += 1;
        }
        value
    }

    FirmwareVersion {
        major: component(env!("CARGO_PKG_VERSION_MAJOR")),
        minor: component(env!("CARGO_PKG_VERSION_MINOR")),
        patch: component(env!("CARGO_PKG_VERSION_PATCH")),
    }
};

impl Handle<GetVersion> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<ProtocolVersion, RynkError> {
        Ok(ProtocolVersion::CURRENT)
    }
}

impl Handle<GetCapabilities> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<DeviceCapabilities, RynkError> {
        let (rows, cols, num_layers) = self.ctx.keymap_dimensions();
        Ok(DeviceCapabilities {
            // Layout (live, from the configured keymap)
            num_layers: num_layers as u8,
            num_rows: rows as u8,
            num_cols: cols as u8,

            // Input device limits (compile-time from keyboard.toml)
            num_encoders: self.ctx.num_encoders() as u8,
            max_combos: constants::MAX_COMBOS as u8,
            max_combo_keys: constants::MAX_COMBO_KEYS as u8,
            max_macros: constants::MAX_MACROS as u8,
            macro_space_size: constants::MACRO_SPACE_SIZE as u16,
            macros_writable: cfg!(feature = "storage"),
            max_morses: constants::MAX_MORSES as u8,
            max_patterns_per_key: constants::MAX_PATTERNS_PER_KEY as u8,
            max_forks: constants::MAX_FORKS as u8,
            max_sticky_profiles: constants::MAX_STICKY_PROFILES as u8,
            max_key_group_items: constants::KEY_GROUP_ITEMS as u8,
            key_group_pool_size: constants::KEY_GROUP_POOL_SIZE as u16,
            num_auto_mouse_layers: self.ctx.num_auto_mouse_layers() as u8,

            // Feature flags
            storage_enabled: cfg!(feature = "storage"),
            lighting_enabled: false, // TODO Phase 6: surface light_service

            // Connectivity
            is_split: cfg!(feature = "split"),
            num_split_peripherals: constants::NUM_SPLIT_PERIPHERALS as u8,
            ble_enabled: cfg!(feature = "_ble"),
            num_ble_profiles: if cfg!(feature = "_ble") {
                constants::NUM_BLE_PROFILES as u8
            } else {
                0
            },
            max_connections: constants::NUM_HOST_LINKS as u8,
            #[cfg(all(feature = "_ble", feature = "dongle"))]
            dongle_profile: Some(crate::channel::DONGLE_PROFILE),
            #[cfg(not(all(feature = "_ble", feature = "dongle")))]
            dongle_profile: None,

            // Protocol limits
            max_payload_size: RYNK_MAX_PAYLOAD_SIZE as u16,
            max_bulk_keys: MAX_BULK_KEYS as u8,
            max_bulk_items: MAX_BULK_ITEMS as u8,
            bulk_transfer_supported: true,
        })
    }
}

impl Handle<Reboot> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<(), RynkError> {
        // Fire-and-forget: synchronous reset never returns on real hardware.
        crate::boot::reboot_keyboard();
        Ok(())
    }
}

impl Handle<BootloaderJump> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<(), RynkError> {
        // Fire-and-forget, same reasoning as `Reboot`.
        crate::boot::jump_to_bootloader();
        Ok(())
    }
}

impl Handle<StorageReset> for RynkService<'_> {
    async fn handle(&self, mode: StorageResetMode) -> Result<(), RynkError> {
        if mode != StorageResetMode::Full {
            // TODO: Reset required storage range
            return Err(RynkError::Unimplemented);
        }
        self.ctx.reset_storage().await;
        Ok(())
    }
}

// Lock endpoints are served by the session's own gate, and stay dispatchable
// while locked.

impl Handle<GetLockStatus> for HostLock<'_> {
    async fn handle(&self, _: ()) -> Result<LockStatus, RynkError> {
        Ok(self.status())
    }
}

impl Handle<UnlockPoll> for HostLock<'_> {
    async fn handle(&self, _: ()) -> Result<LockStatus, RynkError> {
        Ok(self.poll())
    }
}

impl Handle<Lock> for HostLock<'_> {
    async fn handle(&self, _: ()) -> Result<(), RynkError> {
        self.lock();
        Ok(())
    }
}

impl Handle<GetDeviceInfo> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<DeviceInfo, RynkError> {
        Ok(DeviceInfo {
            rmk_version: RMK_VERSION,
            vendor_id: self.device.vid,
            product_id: self.device.pid,
            manufacturer: truncated(self.device.manufacturer),
            product_name: truncated(self.device.product_name),
            serial_number: self.device.serial_number.clone(),
        })
    }
}

/// Copy `s` into the bounded wire string; over-long input is cut at the last
/// whole char that fits, so multi-byte content can never panic or split.
fn truncated(s: &str) -> heapless::String<DEVICE_INFO_STRING_MAX_LEN> {
    let mut out = heapless::String::new();
    for c in s.chars() {
        if out.push(c).is_err() {
            break;
        }
    }
    out
}
