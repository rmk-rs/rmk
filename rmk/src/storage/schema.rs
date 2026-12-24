use core::marker::PhantomData;

use postcard::experimental::max_size::MaxSize;
#[cfg(feature = "host")]
use rmk_types::action::{EncoderAction, KeyAction};
#[cfg(feature = "host")]
use rmk_types::combo::Combo as ComboConfig;
#[cfg(any(feature = "_ble", test))]
use rmk_types::connection::ConnectionType;
#[cfg(feature = "host")]
use rmk_types::constants::MACRO_CHUNK_SIZE;
#[cfg(feature = "host")]
use rmk_types::fork::Fork;
#[cfg(feature = "host")]
use rmk_types::morse::Morse;
use rmk_types::morse::MorseProfile;
use sequential_storage::map::{Key as MapKey, SerializationError};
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

#[cfg(feature = "_ble")]
mod bond_serde {
    use bt_hci::param::{AddrKind, BdAddr};
    use postcard::experimental::max_size::MaxSize;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
    use trouble_host::prelude::{Address, Identity, SecurityLevel};
    use trouble_host::{BondInformation, IdentityResolvingKey, LongTermKey};

    /// Fixed-width wire representation of `BondInformation`: stores 128-bit keys as raw
    /// bytes instead of `u128` varints and avoids depending on `trouble-host` feature flags.
    #[derive(Serialize, Deserialize, MaxSize)]
    pub(super) struct StoredBond {
        ltk: [u8; 16],
        addr_kind: u8,
        addr: [u8; 6],
        // `IdentityResolvingKey` wraps `NonZeroU128`, so all-zero encodes `None`.
        irk: [u8; 16],
        is_bonded: bool,
        security_level: u8,
    }

    pub(super) fn serialize<S: Serializer>(bond: &BondInformation, serializer: S) -> Result<S::Ok, S::Error> {
        StoredBond {
            ltk: bond.ltk.to_le_bytes(),
            addr_kind: bond.identity.addr.kind.into_inner(),
            addr: bond.identity.addr.addr.into_inner(),
            irk: bond.identity.irk.map_or([0; 16], IdentityResolvingKey::to_le_bytes),
            is_bonded: bond.is_bonded,
            security_level: match bond.security_level {
                SecurityLevel::NoEncryption => 0,
                SecurityLevel::Encrypted => 1,
                SecurityLevel::EncryptedAuthenticated => 2,
            },
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BondInformation, D::Error> {
        let raw = StoredBond::deserialize(deserializer)?;
        let security_level = match raw.security_level {
            0 => SecurityLevel::NoEncryption,
            1 => SecurityLevel::Encrypted,
            2 => SecurityLevel::EncryptedAuthenticated,
            _ => return Err(de::Error::custom("")),
        };
        Ok(BondInformation::new(
            Identity {
                addr: Address::new(AddrKind::new(raw.addr_kind), BdAddr::new(raw.addr)),
                irk: IdentityResolvingKey::from_le_bytes(raw.irk),
            },
            LongTermKey::from_le_bytes(raw.ltk),
            security_level,
            raw.is_bonded,
        ))
    }
}

/// Persisted BLE host/dongle profile bond information.
#[cfg(feature = "_ble")]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ProfileInfo {
    pub(crate) profile: u8,
    pub(crate) removed: bool,
    #[serde(with = "bond_serde")]
    pub(crate) info: BondInformation,
    /// Raw bytes of the trouble-host `ClientAttTable` for this peer.
    /// Reconstructed via `ClientAttTableView::try_from_raw` when applied to the stack.
    pub(crate) cccd_table: heapless::Vec<u8, CCCD_TABLE_SIZE>,
}

#[cfg(feature = "_ble")]
impl MaxSize for ProfileInfo {
    const POSTCARD_MAX_SIZE: usize = u8::POSTCARD_MAX_SIZE
        + bool::POSTCARD_MAX_SIZE
        + bond_serde::StoredBond::POSTCARD_MAX_SIZE
        + <heapless::Vec<u8, CCCD_TABLE_SIZE>>::POSTCARD_MAX_SIZE;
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

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, MaxSize)]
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
}

impl From<&config::BehaviorConfig> for BehaviorConfig {
    fn from(behavior: &config::BehaviorConfig) -> Self {
        // default_layer persists under its own key (restored in `KeymapData::read_from_storage`), not here.
        Self {
            prior_idle_time: behavior.morse.prior_idle_time.as_millis() as u16,
            morse_default_profile: behavior.morse.default_profile,
            combo_timeout: behavior.combo.timeout.as_millis() as u16,
            one_shot_timeout: behavior.one_shot.timeout.as_millis() as u16,
            tap_interval: behavior.tap.tap_interval,
            tap_capslock_interval: behavior.tap.tap_capslock_interval,
        }
    }
}

// Postcard tags are declaration positions; append new variants at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum StorageKey {
    StorageConfig,
    DefaultLayer,
    LayoutOption,
    BehaviorConfig,
    ConnectionType,
    // One `MACRO_CHUNK_SIZE`-byte piece of the macro buffer, keyed by its index.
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
    // A slot the board defines, see `crate::storage::store_user_data`.
    UserData(u8),
    #[cfg(feature = "host")]
    AutoMouseLayer(u8),
}

const fn max_size(sizes: &[usize]) -> usize {
    let mut max = 0;
    let mut i = 0;
    while i < sizes.len() {
        if sizes[i] > max {
            max = sizes[i];
        }
        i += 1;
    }
    max
}

const fn when(enabled: bool, size: usize) -> usize {
    if enabled { size } else { 0 }
}

/// Largest postcard-encoded payload returned by `storage::read`.
pub(crate) const MAX_READ_SIZE: usize = max_size(&[
    u32::POSTCARD_MAX_SIZE,
    u8::POSTCARD_MAX_SIZE,
    <heapless::Vec<u8, USER_DATA_MAX_SIZE>>::POSTCARD_MAX_SIZE,
    #[cfg(any(feature = "_ble", test))]
    ConnectionType::POSTCARD_MAX_SIZE,
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress::POSTCARD_MAX_SIZE,
    #[cfg(feature = "_ble")]
    ProfileInfo::POSTCARD_MAX_SIZE,
]);

/// Largest postcard-encoded payload of any storage entry enabled in this build.
pub(crate) const MAX_VALUE_SIZE: usize = max_size(&[
    MAX_READ_SIZE,
    #[cfg(any(feature = "host", test))]
    BehaviorConfig::POSTCARD_MAX_SIZE,
    #[cfg(feature = "host")]
    when(
        crate::MACRO_SPACE_SIZE >= MACRO_CHUNK_SIZE,
        <[u8; MACRO_CHUNK_SIZE]>::POSTCARD_MAX_SIZE,
    ),
    #[cfg(feature = "host")]
    KeyAction::POSTCARD_MAX_SIZE,
    #[cfg(feature = "host")]
    EncoderAction::POSTCARD_MAX_SIZE,
    #[cfg(feature = "host")]
    when(crate::MAX_COMBOS > 0, ComboConfig::POSTCARD_MAX_SIZE),
    #[cfg(feature = "host")]
    when(crate::MAX_FORKS > 0, Fork::POSTCARD_MAX_SIZE),
    #[cfg(feature = "host")]
    when(crate::MAX_MORSES > 0, Morse::POSTCARD_MAX_SIZE),
    #[cfg(feature = "host")]
    when(crate::MAX_AUTO_MOUSE_LAYERS > 0, AutoMouseLayer::POSTCARD_MAX_SIZE),
]);

/// A [`StorageKey`] statically tagged with its persisted value type `V`.
///
/// Serialization and deserialization happen at each caller while the storage
/// task moves raw postcard bytes over `FLASH_CHANNEL` / `REPLY`, preserving
/// compile-time key/value safety and letting LTO drop unused item codecs.
pub(crate) struct EntryKey<V>(pub(crate) StorageKey, PhantomData<fn() -> V>);

impl<V: MaxSize> EntryKey<V> {
    const fn new(raw: StorageKey) -> Self {
        Self::new_if::<true>(raw)
    }

    const fn new_if<const ENABLED: bool>(raw: StorageKey) -> Self {
        const { core::assert!(!ENABLED || V::POSTCARD_MAX_SIZE <= MAX_VALUE_SIZE) };
        Self(raw, PhantomData)
    }
}

impl<V: serde::de::DeserializeOwned> EntryKey<V> {
    #[inline]
    pub(crate) fn decode(&self, bytes: &[u8]) -> Result<V, postcard::Error> {
        postcard::from_bytes(bytes)
    }
}

impl StorageKey {
    pub(crate) const fn storage_config() -> EntryKey<u32> {
        EntryKey::new(Self::StorageConfig)
    }
    pub(crate) const fn default_layer() -> EntryKey<u8> {
        EntryKey::new(Self::DefaultLayer)
    }
    #[cfg(any(feature = "host", test))]
    pub(crate) const fn layout_option() -> EntryKey<u32> {
        EntryKey::new(Self::LayoutOption)
    }
    #[cfg(any(feature = "host", test))]
    pub(crate) const fn behavior_config() -> EntryKey<BehaviorConfig> {
        EntryKey::new(Self::BehaviorConfig)
    }
    #[cfg(any(feature = "_ble", test))]
    pub(crate) const fn connection_type() -> EntryKey<ConnectionType> {
        EntryKey::new(Self::ConnectionType)
    }
    #[cfg(feature = "host")]
    pub(crate) const fn macro_chunk(idx: u8) -> EntryKey<[u8; MACRO_CHUNK_SIZE]> {
        EntryKey::new_if::<{ crate::MACRO_SPACE_SIZE >= MACRO_CHUNK_SIZE }>(Self::MacroChunk(idx))
    }
    #[cfg(feature = "host")]
    pub(crate) const fn keymap(layer: u8, row: u8, col: u8) -> EntryKey<KeyAction> {
        EntryKey::new(Self::Keymap { layer, row, col })
    }
    #[cfg(feature = "host")]
    pub(crate) const fn encoder(layer: u8, idx: u8) -> EntryKey<EncoderAction> {
        EntryKey::new(Self::Encoder { layer, idx })
    }
    #[cfg(feature = "host")]
    pub(crate) const fn combo(idx: u8) -> EntryKey<ComboConfig> {
        EntryKey::new_if::<{ crate::MAX_COMBOS > 0 }>(Self::Combo(idx))
    }
    #[cfg(feature = "host")]
    pub(crate) const fn fork(idx: u8) -> EntryKey<Fork> {
        EntryKey::new_if::<{ crate::MAX_FORKS > 0 }>(Self::Fork(idx))
    }
    #[cfg(feature = "host")]
    pub(crate) const fn morse(idx: u8) -> EntryKey<Morse> {
        EntryKey::new_if::<{ crate::MAX_MORSES > 0 }>(Self::Morse(idx))
    }
    #[cfg(all(feature = "_ble", feature = "split"))]
    pub(crate) const fn peer_address(id: u8) -> EntryKey<PeerAddress> {
        EntryKey::new(Self::PeerAddress(id))
    }
    #[cfg(feature = "_ble")]
    pub(crate) const fn active_ble_profile() -> EntryKey<u8> {
        EntryKey::new(Self::ActiveBleProfile)
    }
    #[cfg(feature = "_ble")]
    pub(crate) const fn bond_info(profile: u8) -> EntryKey<ProfileInfo> {
        EntryKey::new(Self::BondInfo(profile))
    }
    pub(crate) const fn user_data(slot: u8) -> EntryKey<heapless::Vec<u8, USER_DATA_MAX_SIZE>> {
        EntryKey::new(Self::UserData(slot))
    }
    #[cfg(feature = "host")]
    pub(crate) const fn auto_mouse_layer(idx: u8) -> EntryKey<AutoMouseLayer> {
        EntryKey::new_if::<{ crate::MAX_AUTO_MOUSE_LAYERS > 0 }>(Self::AutoMouseLayer(idx))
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
    // Features gate variants of `StorageKey`, shifting their postcard tags.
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
