use postcard::experimental::max_size::MaxSize;
#[cfg(feature = "host")]
use rmk_types::action::{EncoderAction, KeyAction};
#[cfg(feature = "host")]
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::connection::ConnectionType;
#[cfg(feature = "host")]
use rmk_types::constants::MACRO_CHUNK_SIZE;
#[cfg(feature = "host")]
use rmk_types::fork::Fork;
#[cfg(feature = "vial")]
use rmk_types::key_group::BuiltinKeyGroup;
#[cfg(feature = "rynk")]
use rmk_types::key_group::KeyGroup;
#[cfg(feature = "host")]
use rmk_types::morse::Morse;
use rmk_types::morse::MorseProfile;
use sequential_storage::map::{Key as MapKey, PostcardValue, SerializationError};
#[cfg(feature = "_ble")]
use trouble_host::prelude::{Address, Identity, SecurityLevel};
#[cfg(feature = "_ble")]
use trouble_host::{BondInformation, LongTermKey};

use crate::config;
#[cfg(feature = "host")]
use crate::config::behavior::AutoMouseLayer;

/// The most one user slot holds. Changing it reframes stored values, but the new
/// commit also changes [`SCHEMA_HASH`], so the next boot reinitializes on its own.
pub const USER_DATA_MAX_SIZE: usize = 16;

/// Size of a bonded peer's saved client attribute (CCCD) table. Matches trouble-host's
/// per-connection client attribute buffer.
#[cfg(feature = "_ble")]
pub(crate) const CCCD_TABLE_SIZE: usize = trouble_host::config::CLIENT_ATT_TABLE_SIZE;

/// Returns the maximum number of bytes required to encode `T`.
#[cfg(feature = "_ble")]
pub const fn varint_max<T: Sized>() -> usize {
    const BITS_PER_BYTE: usize = 8;
    const BITS_PER_VARINT_BYTE: usize = 7;
    let bits = core::mem::size_of::<T>() * BITS_PER_BYTE;
    let roundup_bits = bits + (BITS_PER_VARINT_BYTE - 1);
    roundup_bits / BITS_PER_VARINT_BYTE
}

/// Persisted BLE host/dongle profile bond information.
#[cfg(feature = "_ble")]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ProfileInfo {
    pub(crate) profile: u8,
    pub(crate) removed: bool,
    pub(crate) info: BondInformation,
    /// Raw bytes of the trouble-host `ClientAttTable` for this peer.
    /// Reconstructed via `ClientAttTableView::try_from_raw` when applied to the stack.
    pub(crate) cccd_table: heapless::Vec<u8, CCCD_TABLE_SIZE>,
}

#[cfg(feature = "_ble")]
impl postcard::experimental::max_size::MaxSize for ProfileInfo {
    const POSTCARD_MAX_SIZE: usize = varint_max::<Self>();
}

#[cfg(feature = "_ble")]
impl Default for ProfileInfo {
    fn default() -> Self {
        Self {
            profile: 0,
            removed: false,
            info: BondInformation::new(
                Identity {
                    addr: Address::default(),
                    irk: None,
                },
                LongTermKey(0),
                SecurityLevel::NoEncryption,
                false,
            ),
            cccd_table: heapless::Vec::new(),
        }
    }
}

/// Persisted BLE split peer address.
#[cfg(all(feature = "_ble", feature = "split"))]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PeerAddress {
    pub peer_id: u8,
    pub is_valid: bool,
    pub address: [u8; 6],
}

#[cfg(all(feature = "_ble", feature = "split"))]
impl PeerAddress {
    pub(crate) fn new(peer_id: u8, is_valid: bool, address: [u8; 6]) -> Self {
        Self {
            peer_id,
            is_valid,
            address,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum StorageKey {
    StorageConfig,
    DefaultLayer,
    LayoutOption,
    BehaviorConfig,
    ConnectionType,
    /// One `MACRO_CHUNK_SIZE`-byte piece of the macro buffer, keyed by its index.
    #[cfg(feature = "host")]
    MacroChunk(u8),
    #[cfg(feature = "host")]
    Keymap {
        layer: u8,
        row: u8,
        col: u8,
    },
    #[cfg(feature = "host")]
    Encoder {
        layer: u8,
        idx: u8,
    },
    #[cfg(feature = "host")]
    Combo(u8),
    #[cfg(feature = "host")]
    Fork(u8),
    #[cfg(feature = "host")]
    Morse(u8),
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress(u8),
    #[cfg(feature = "_ble")]
    ActiveBleProfile,
    #[cfg(feature = "_ble")]
    BondInfo(u8),
    /// A slot the board defines, see [`crate::storage::store_user_data`].
    UserData(u8),
    #[cfg(feature = "host")]
    AutoMouseLayer(u8),
}

/// A Storage item is actually a storage (key, value) pair.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub(crate) enum StorageItem {
    StorageConfig(u32),
    DefaultLayer(u8),
    LayoutOption(u32),
    BehaviorConfig(BehaviorConfig),
    ConnectionType(ConnectionType),
    #[cfg(feature = "host")]
    MacroChunk {
        idx: u8,
        bytes: [u8; MACRO_CHUNK_SIZE],
    },
    #[cfg(feature = "host")]
    Keymap {
        layer: u8,
        row: u8,
        col: u8,
        action: KeyAction,
    },
    #[cfg(feature = "host")]
    Encoder {
        layer: u8,
        idx: u8,
        action: EncoderAction,
    },
    #[cfg(feature = "host")]
    Combo {
        idx: u8,
        config: ComboConfig,
    },
    #[cfg(feature = "host")]
    Fork {
        idx: u8,
        fork: Fork,
    },
    #[cfg(feature = "host")]
    Morse {
        idx: u8,
        morse: Morse,
    },
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress(PeerAddress),
    #[cfg(feature = "_ble")]
    BondInfo(ProfileInfo),
    #[cfg(feature = "_ble")]
    ActiveBleProfile(u8),
    UserData {
        slot: u8,
        data: heapless::Vec<u8, USER_DATA_MAX_SIZE>,
    },
    #[cfg(feature = "host")]
    AutoMouseLayer {
        idx: u8,
        config: AutoMouseLayer,
    },
}

impl StorageItem {
    pub(crate) fn split(self) -> (StorageKey, StorageValue) {
        match self {
            Self::StorageConfig(v) => (StorageKey::StorageConfig, StorageValue::StorageConfig(v)),
            Self::DefaultLayer(v) => (StorageKey::DefaultLayer, StorageValue::DefaultLayer(v)),
            Self::LayoutOption(v) => (StorageKey::LayoutOption, StorageValue::LayoutOption(v)),
            Self::BehaviorConfig(v) => (StorageKey::BehaviorConfig, StorageValue::BehaviorConfig(v)),
            Self::ConnectionType(v) => (StorageKey::ConnectionType, StorageValue::ConnectionType(v)),
            #[cfg(feature = "host")]
            Self::MacroChunk { idx, bytes } => (StorageKey::MacroChunk(idx), StorageValue::MacroChunk(bytes)),
            #[cfg(feature = "host")]
            Self::Keymap {
                layer,
                row,
                col,
                action,
            } => (StorageKey::Keymap { layer, row, col }, StorageValue::KeyAction(action)),
            #[cfg(feature = "host")]
            Self::Encoder { layer, idx, action } => {
                (StorageKey::Encoder { layer, idx }, StorageValue::EncoderAction(action))
            }
            #[cfg(feature = "host")]
            Self::Combo { idx, config } => (StorageKey::Combo(idx), StorageValue::Combo(config)),
            #[cfg(feature = "host")]
            Self::Fork { idx, fork } => (StorageKey::Fork(idx), StorageValue::Fork(fork)),
            #[cfg(feature = "host")]
            Self::Morse { idx, morse } => (StorageKey::Morse(idx), StorageValue::Morse(morse)),
            #[cfg(all(feature = "_ble", feature = "split"))]
            Self::PeerAddress(v) => (StorageKey::PeerAddress(v.peer_id), StorageValue::PeerAddress(v)),
            #[cfg(feature = "_ble")]
            Self::BondInfo(v) => (StorageKey::BondInfo(v.profile), StorageValue::BondInfo(v)),
            #[cfg(feature = "_ble")]
            Self::ActiveBleProfile(v) => (StorageKey::ActiveBleProfile, StorageValue::ActiveBleProfile(v)),
            Self::UserData { slot, data } => (StorageKey::UserData(slot), StorageValue::UserData(data)),
            #[cfg(feature = "host")]
            Self::AutoMouseLayer { idx, config } => {
                (StorageKey::AutoMouseLayer(idx), StorageValue::AutoMouseLayer(config))
            }
        }
    }
}

impl MapKey for StorageKey {
    fn serialize_into(&self, buffer: &mut [u8]) -> Result<usize, SerializationError> {
        postcard::to_slice(self, buffer)
            .map(|used| used.len())
            .map_err(Into::into)
    }

    fn deserialize_from(buffer: &[u8]) -> Result<(Self, usize), SerializationError> {
        let (key, rest): (Self, &[u8]) = postcard::take_from_bytes(buffer).map_err(SerializationError::from)?;
        Ok((key, buffer.len() - rest.len()))
    }

    fn get_len(buffer: &[u8]) -> Result<usize, SerializationError> {
        Self::deserialize_from(buffer).map(|(_, len)| len)
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum StorageValue {
    /// The [`SCHEMA_HASH`] of the firmware that wrote this storage.
    StorageConfig(u32),
    DefaultLayer(u8),
    LayoutOption(u32),
    BehaviorConfig(BehaviorConfig),
    ConnectionType(ConnectionType),
    #[cfg(feature = "host")]
    MacroChunk([u8; MACRO_CHUNK_SIZE]),
    #[cfg(feature = "host")]
    KeyAction(KeyAction),
    #[cfg(feature = "host")]
    EncoderAction(EncoderAction),
    #[cfg(feature = "host")]
    Combo(ComboConfig),
    #[cfg(feature = "host")]
    Fork(Fork),
    #[cfg(feature = "host")]
    Morse(Morse),
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress(PeerAddress),
    #[cfg(feature = "_ble")]
    BondInfo(ProfileInfo),
    #[cfg(feature = "_ble")]
    ActiveBleProfile(u8),
    UserData(heapless::Vec<u8, USER_DATA_MAX_SIZE>),
    #[cfg(feature = "host")]
    AutoMouseLayer(AutoMouseLayer),
}

impl<'a> PostcardValue<'a> for StorageValue {}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, MaxSize)]
#[cfg_attr(not(feature = "rynk"), derive(Copy))]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct BehaviorConfig {
    // Timeouts and intervals are stored as milliseconds.
    pub(crate) prior_idle_time: u16,
    pub(crate) morse_default_profile: MorseProfile,
    pub(crate) combo_timeout: u16,
    pub(crate) one_shot_timeout: u16,
    pub(crate) tap_interval: u16,
    // macOS treats capslock specially, so tapping it needs its own interval
    pub(crate) tap_capslock_interval: u16,
    pub(crate) auto_shift_enabled: bool,
    pub(crate) auto_shift_timeout: u16,
    pub(crate) auto_shift_modifiers: bool,
    pub(crate) auto_shift_repeat: bool,
    pub(crate) auto_shift_no_auto_repeat: bool,
    #[cfg(feature = "rynk")]
    pub(crate) auto_shift_keys: KeyGroup,
    #[cfg(feature = "vial")]
    pub(crate) auto_shift_builtin: BuiltinKeyGroup,
}

impl BehaviorConfig {
    pub(crate) fn from_config(
        behavior: &config::BehaviorConfig,
        #[cfg(feature = "rynk")] auto_shift_keys: KeyGroup,
        #[cfg(feature = "vial")] auto_shift_builtin: BuiltinKeyGroup,
    ) -> Self {
        // default_layer persists under its own key (restored in `KeymapData::read_from_storage`), not here.
        Self {
            prior_idle_time: behavior.morse.prior_idle_time.as_millis() as u16,
            morse_default_profile: behavior.morse.default_profile,
            combo_timeout: behavior.combo.timeout.as_millis() as u16,
            one_shot_timeout: behavior.one_shot.timeout.as_millis() as u16,
            tap_interval: behavior.tap.tap_interval,
            tap_capslock_interval: behavior.tap.tap_capslock_interval,
            auto_shift_enabled: behavior.auto_shift.enabled,
            auto_shift_timeout: behavior.auto_shift.timeout_ms,
            auto_shift_modifiers: behavior.auto_shift.modifiers,
            auto_shift_repeat: behavior.auto_shift.repeat,
            auto_shift_no_auto_repeat: behavior.auto_shift.no_auto_repeat,
            #[cfg(feature = "rynk")]
            auto_shift_keys,
            #[cfg(feature = "vial")]
            auto_shift_builtin,
        }
    }
}

/// The FNV-1a offset basis, the seed [`SCHEMA_HASH`] folds its byte runs into.
const FNV_OFFSET: u32 = 0x811c_9dc5;

/// FNV-1a over `bytes`, continuing `hash`.
const fn fnv_hash(mut hash: u32, bytes: &[u8]) -> u32 {
    let mut i = 0;
    while i < bytes.len() {
        hash = (hash ^ bytes[i] as u32).wrapping_mul(0x0100_0193);
        i += 1;
    }
    hash
}

/// FNV-1a over everything that frames stored bytes: rmk version, commit and features.
/// A mismatch could decode an item as the wrong variant, so the storage is erased.
pub(crate) const SCHEMA_HASH: u32 = {
    let mut hash = fnv_hash(FNV_OFFSET, env!("CARGO_PKG_VERSION").as_bytes());
    hash = fnv_hash(hash, env!("RMK_COMMIT").as_bytes());
    // Features gate variants of the two enums, shifting their postcard tags.
    hash = fnv_hash(hash, env!("RMK_FEATURES").as_bytes());
    // `keyboard.toml` sizes decide how a stored value is framed.
    #[cfg(feature = "host")]
    {
        hash = fnv_hash(hash, &(crate::MACRO_SPACE_SIZE as u32).to_le_bytes());
        hash = fnv_hash(hash, &(crate::COMBO_SIZE as u32).to_le_bytes());
        hash = fnv_hash(hash, &(crate::MORSE_SIZE as u32).to_le_bytes());
        hash = fnv_hash(hash, &(crate::KEY_GROUP_ITEMS as u32).to_le_bytes());
    }
    hash
};
