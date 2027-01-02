use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use config::{Config, File, FileFormat};
use serde::{Deserialize, de};
use serde_inline_default::serde_inline_default;

use crate::resolved::build_constants::EventChannel;

/// Event channel default configuration
const EVENT_DEFAULT_CONFIG: &str = include_str!("default_config/event_default.toml");

mod battery;
pub use battery::BatteryTomlConfig;

pub(crate) mod chip;
pub(crate) mod communication;
pub mod resolved;
#[rustfmt::skip]
pub mod usb_interrupt_map;
pub(crate) mod behavior;
pub(crate) mod board;
pub(crate) mod keycode_alias;
pub(crate) mod keymap;
pub mod layout;
pub use layout::{STOCK_WIDTHS, layout_blob_from_toml, layout_info_from_toml};

/// Bytes in one persisted macro chunk, shared by configuration and firmware.
pub const MACRO_CHUNK_SIZE: usize = 32;

/// Protocol-level capacity ceilings for wire-format Vec sizes.
///
/// These define the maximum values any firmware may use for protocol
/// Vec capacities (`COMBO_SIZE`, `MORSE_SIZE`, etc.). The host tool compiles
/// against these as upper bounds. Any firmware with `rynk` enabled
/// must satisfy `value <= ceiling` at compile time.
///
/// Constant names mirror the generated constants with a `MAX_` prefix:
/// `COMBO_SIZE` is bounded by `MAX_COMBO_SIZE`, etc.
pub mod protocol_limits {
    /// Max keys in a combo trigger — ceiling for `COMBO_SIZE`
    pub const MAX_COMBO_SIZE: usize = 16;
    /// Max pattern entries per morse key — ceiling for `MORSE_SIZE`
    pub const MAX_MORSE_SIZE: usize = 32;
    /// The u8 storage index addresses chunks 0 through 255.
    pub const MAX_MACRO_SPACE_SIZE: usize = super::MACRO_CHUNK_SIZE * (u8::MAX as usize + 1);
    /// Max key positions in an unlock challenge.
    pub const MAX_UNLOCK_KEYS_SIZE: usize = 4;
    /// Max custom items per key group — ceiling for `KEY_GROUP_ITEMS`
    pub const MAX_KEY_GROUP_ITEMS: usize = 32;
}

pub(crate) fn validate_unlock_keys(
    section: &str,
    unlock_keys: &[[u8; 2]],
    layout: Option<&LayoutTomlConfig>,
) -> Result<(), String> {
    if unlock_keys.len() > protocol_limits::MAX_UNLOCK_KEYS_SIZE {
        return Err(format!(
            "{section}.unlock_keys has {} entries, the max is {}",
            unlock_keys.len(),
            protocol_limits::MAX_UNLOCK_KEYS_SIZE
        ));
    }

    if let Some(layout) = layout {
        for key in unlock_keys {
            let (row, col) = (key[0], key[1]);
            if row >= layout.rows || col >= layout.cols {
                return Err(format!(
                    "{section}.unlock_keys position ({row}, {col}) is outside the {}x{} matrix",
                    layout.rows, layout.cols
                ));
            }
        }
    }

    Ok(())
}

/// Configurations for RMK keyboard.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(unused)]
pub struct KeyboardTomlConfig {
    /// Basic keyboard info
    keyboard: Option<KeyboardInfo>,
    /// Matrix of the keyboard, only for non-split keyboards
    matrix: Option<MatrixConfig>,
    // Aliases for key maps
    aliases: Option<HashMap<String, String>>,
    /// Keymap config: layer count and the per-layer key actions (`[[keymap.layer]]`).
    keymap: Option<KeymapTomlConfig>,
    /// Layout config: the physical key arrangement (`map`) plus the rendered layout.
    /// For split keyboards, the total row/col is defined in this section.
    layout: Option<LayoutTomlConfig>,
    /// Behavior config
    behavior: Option<BehaviorConfig>,
    /// Light config
    light: Option<LightConfig>,
    /// Storage config
    storage: Option<StorageConfig>,
    /// DFU partition config (embassy-boot)
    dfu: Option<DfuTomlConfig>,
    /// Battery inputs for a unibody keyboard.
    pub(crate) battery: Option<BatteryTomlConfig>,
    /// Ble config
    pub(crate) ble: Option<BleConfig>,
    /// Chip-specific configs (e.g., [chip.nrf52840])
    chip: Option<HashMap<String, ChipConfig>>,
    /// Dependency config
    #[serde(default)]
    dependency: DependencyConfig,
    /// Split config
    split: Option<SplitConfig>,
    /// Input device config
    input_device: Option<InputDeviceConfig>,
    /// Display config
    display: Option<DisplayConfig>,
    /// Output Pin config
    output: Option<Vec<OutputConfig>>,
    /// Set host configurations
    #[serde(default)]
    pub(crate) host: HostConfig,
    /// RMK config constants
    #[serde(default)]
    pub(crate) rmk: RmkConstantsConfig,
    /// Event channel configuration
    /// Default values are loaded from event_default.toml in new_from_toml_path()
    /// build.rs also loads event defaults via new_from_toml_path_with_event_defaults()
    #[serde(default)]
    pub(crate) event: EventConfig,
    /// Whether the user explicitly set a [storage] section in keyboard.toml.
    #[serde(skip)]
    pub(crate) storage_user_set: bool,
    /// Whether the user explicitly set `[storage]` `start_addr`/`num_sectors`
    /// in keyboard.toml (chip defaults don't count).
    #[serde(skip)]
    pub(crate) storage_start_addr_user_set: bool,
    #[serde(skip)]
    pub(crate) storage_num_sectors_user_set: bool,
    /// Whether the user explicitly wrote a [dfu] section in keyboard.toml
    /// (chip defaults contain an empty [dfu] too).
    #[serde(skip)]
    pub(crate) dfu_user_set: bool,
}

impl KeyboardTomlConfig {
    fn parse_from_toml_path<P: AsRef<Path>>(config_toml_path: P, chip_default_config: Option<&str>) -> Self {
        let path = config_toml_path.as_ref();
        let path_str = path
            .to_str()
            .unwrap_or_else(|| panic!("Config path is not valid UTF-8: {:?}", path));

        let mut builder = Config::builder().add_source(File::from_str(EVENT_DEFAULT_CONFIG, FileFormat::Toml));
        if let Some(default_config) = chip_default_config {
            builder = builder.add_source(File::from_str(default_config, FileFormat::Toml));
        }
        builder
            .add_source(File::with_name(path_str))
            .build()
            .unwrap_or_else(|e| panic!("Parse {:?} error: {}", path, e))
            .try_deserialize()
            .unwrap_or_else(|e| panic!("Deserialize {:?} error: {}", path, e))
    }

    /// Load keyboard.toml with event defaults but without chip-specific defaults.
    ///
    /// This is used in build.rs to resolve compile-time constants without
    /// requiring `[keyboard.board]`/`[keyboard.chip]`.
    pub fn new_from_toml_path_with_event_defaults<P: AsRef<Path>>(config_toml_path: P) -> Self {
        let mut config = Self::parse_from_toml_path(config_toml_path, None);
        let storage = config.storage;
        config.set_storage_user_flags(storage.as_ref());
        config.dfu_user_set = config.dfu.is_some();
        config.auto_calculate_parameters();
        config
    }

    pub fn new_from_toml_path<P: AsRef<Path>>(config_toml_path: P) -> Self {
        let path = config_toml_path.as_ref();

        // First pass: load user config with event defaults to get chip model.
        // This allows user's keyboard.toml to omit [event] section.
        let user_config = Self::parse_from_toml_path(path, None);

        let default_config_str = user_config
            .get_chip_model()
            .and_then(|chip| chip.get_default_config_str())
            .unwrap_or_else(|e| panic!("❌ keyboard.toml error: {e}"));

        // Second pass: load with all three config sources
        // Config priority (later sources override earlier ones):
        // 1. Event default config (lowest priority)
        // 2. Chip-specific default config
        // 3. User config (highest priority)
        let mut config = Self::parse_from_toml_path(path, Some(default_config_str));
        config.set_storage_user_flags(user_config.storage.as_ref());
        config.dfu_user_set = user_config.dfu.is_some();
        // Split battery resolution applies the preset per side; only an explicit
        // top-level [battery] should reach its validation error.
        if config.split.is_some() && user_config.battery.is_none() {
            config.battery = None;
        }

        config.auto_calculate_parameters();

        config
    }

    /// Record which `[storage]` keys the user explicitly set, so DFU-related
    /// checks can distinguish them from chip default values.
    fn set_storage_user_flags(&mut self, user_storage: Option<&StorageConfig>) {
        self.storage_user_set = user_storage.is_some_and(|s| s.start_addr.is_some() || s.num_sectors.is_some());
        self.storage_start_addr_user_set = user_storage.is_some_and(|s| s.start_addr.is_some());
        self.storage_num_sectors_user_set = user_storage.is_some_and(|s| s.num_sectors.is_some());
    }

    /// Detect a `[storage]`/`[dfu]` conflict in the user's keyboard.toml.
    ///
    /// While DFU is enabled, the storage region is a partition fixed by the
    /// bootloader's linker script (`rmk-memory.x`, generated by rmk-boot's
    /// build.rs): `start_addr` is overridden to the partition start and
    /// `num_sectors` must match the partition size. Explicit `[storage]`
    /// values have no effect there, so return which keys the user set.
    pub fn dfu_storage_conflict(&self) -> Option<DfuStorageConflict> {
        if !self.dfu_user_set || !self.storage_user_set {
            return None;
        }
        let conflict = DfuStorageConflict {
            start_addr_set: self.storage_start_addr_user_set,
            num_sectors_set: self.storage_num_sectors_user_set,
        };
        (conflict.start_addr_set || conflict.num_sectors_set).then_some(conflict)
    }

    /// Auto calculate some parameters in toml:
    /// - Update max_morses to fit all configured morses
    /// - Update max_patterns_per_key to fit the max number of configured (pattern, action) pairs per morse key
    /// - Update peripheral number based on the number of split boards
    /// - TODO: Update controller number based on the number of split boards
    pub(crate) fn auto_calculate_parameters(&mut self) {
        // Update the number of peripherals
        if let Some(split) = &self.split
            && split.peripheral.len() > self.rmk.num_split_peripherals
        {
            // eprintln!(
            //     "The number of split peripherals is updated to {} from {}",
            //     split.peripheral.len(),
            //     self.rmk.num_split_peripherals
            // );
            self.rmk.num_split_peripherals = split.peripheral.len();
        }

        if let Some(behavior) = &self.behavior {
            // Update the max_patterns_per_key
            if let Some(morse) = &behavior.morse
                && let Some(morses) = &morse.morses
            {
                let mut max_required_patterns = self.rmk.max_patterns_per_key;

                for morse in morses {
                    let tap_actions_len = morse.tap_actions.as_ref().map(|v| v.len()).unwrap_or(0);
                    let hold_actions_len = morse.hold_actions.as_ref().map(|v| v.len()).unwrap_or(0);

                    let n = tap_actions_len.max(hold_actions_len);
                    if n > 15 {
                        panic!("The number of taps per morse is too large, the max number of taps is 15, got {n}");
                    }

                    let morse_actions_len = morse.morse_actions.as_ref().map(|v| v.len()).unwrap_or(0);

                    max_required_patterns =
                        max_required_patterns.max(tap_actions_len + hold_actions_len + morse_actions_len);
                }
                self.rmk.max_patterns_per_key = max_required_patterns;

                // Update the max_morses
                self.rmk.max_morses = self.rmk.max_morses.max(morses.len());
            }

            let auto_mouse_layers = behavior.auto_mouse_layer.as_deref().unwrap_or_default();
            self.rmk.max_auto_mouse_layers.get_or_insert(auto_mouse_layers.len());

            let sticky_profiles = behavior.sticky_key.profiles.len();
            self.rmk
                .max_sticky_profiles
                .get_or_insert(sticky_profiles.min(u8::MAX as usize) as u8);
        } else {
            self.rmk.max_auto_mouse_layers.get_or_insert(0);
            self.rmk.max_sticky_profiles.get_or_insert(0);
        }
    }
}

/// Keyboard constants configuration for performance and hardware limits
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RmkConstantsConfig {
    /// The size of the largest custom message.
    pub max_custom_message_size: usize,
    /// Maximum number of combos keyboard can store
    #[serde(deserialize_with = "check_max_combos")]
    pub max_combos: usize,
    /// Maximum number of keys pressed simultaneously in a combo
    pub max_combo_keys: usize,
    /// Maximum number of forks for conditional key actions
    #[serde(deserialize_with = "check_max_forks")]
    pub max_forks: usize,
    /// Maximum number of morses keyboard can store
    #[serde(deserialize_with = "check_max_morses")]
    pub max_morses: usize,
    /// Capacity of the morse profile table (named profiles in `[behavior.morse.profiles]`)
    #[serde(deserialize_with = "check_max_morse_profiles")]
    pub max_morse_profiles: usize,
    /// Maximum number of patterns a morse key can handle
    #[serde(deserialize_with = "check_max_patterns_per_key")]
    pub max_patterns_per_key: usize,
    /// Maximum number of macros, default and host-written together
    #[serde(deserialize_with = "check_max_macros")]
    pub max_macros: usize,
    /// Bytes of the buffer every macro shares, a multiple of 32
    #[serde(deserialize_with = "check_macro_space_size")]
    pub macro_space_size: usize,
    /// Default debounce time in ms
    pub debounce_time: u16,
    /// Delay between complete normal-matrix scans in microseconds; zero only yields.
    pub matrix_scan_interval_us: u32,
    /// Report channel size
    pub report_channel_size: usize,
    /// Vial channel size
    pub vial_channel_size: usize,
    /// Flash channel size
    pub flash_channel_size: usize,
    /// The number of the split peripherals
    pub num_split_peripherals: usize,
    /// The number of available BLE profiles
    pub num_ble_profiles: usize,
    /// Unibody/split central sleep timeout in seconds, independent of transport (0 = disabled).
    pub split_central_sleep_timeout_seconds: u32,
    /// Maximum number of auto mouse layer entries; auto-derived from `[[behavior.auto_mouse_layer]]` if unset.
    pub max_auto_mouse_layers: Option<usize>,
    /// Capacity of the sticky profile table (named profiles in `[behavior.sticky_key.profiles]`);
    /// auto-derived from configured named profiles if unset.
    pub max_sticky_profiles: Option<u8>,
    /// Maximum number of simultaneously active sticky keys.
    #[serde(deserialize_with = "check_max_active_stickies")]
    pub max_active_stickies: usize,
    /// Maximum custom items in a single key group
    pub max_key_group_items: usize,
    /// Shared pool capacity (in entries, 3 bytes each) for custom key group items; defaults to
    /// `max_auto_mouse_layers * max_key_group_items` plus, with Rynk, compiled-in sticky `ignore`
    /// items and 32 entries of runtime headroom (`max(32, max_key_group_items)`).
    pub key_group_pool_size: Option<usize>,
    /// Exact RAM of each Rynk RX/TX frame buffer (bytes), payload capacity and bulk counts derive from it.
    /// Default 488 fills exactly two BLE notifications.
    pub rynk_buffer_size: usize,
    /// Length of one dongle pairing window in seconds: repeated while no
    /// keyboard is bonded, opened once at power-on otherwise (dongle firmware only)
    pub dongle_pairing_window_secs: u32,
}

fn check_max_combos<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value = Deserialize::deserialize(deserializer)?;
    if value > u8::MAX as usize {
        return Err(de::Error::custom(format!(
            "max_combos must be between 0 and 255, got {value}"
        )));
    }
    Ok(value)
}

fn check_max_macros<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value = Deserialize::deserialize(deserializer)?;
    if value > u8::MAX as usize {
        return Err(de::Error::custom(format!(
            "max_macros must be between 0 and 255, got {value}"
        )));
    }
    Ok(value)
}

fn check_macro_space_size<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value: usize = Deserialize::deserialize(deserializer)?;
    if !value.is_multiple_of(MACRO_CHUNK_SIZE) || value > protocol_limits::MAX_MACRO_SPACE_SIZE {
        return Err(de::Error::custom(format!(
            "macro_space_size must be a multiple of {MACRO_CHUNK_SIZE} between 0 and {}, got {value}",
            protocol_limits::MAX_MACRO_SPACE_SIZE
        )));
    }
    Ok(value)
}

fn check_max_morses<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value = Deserialize::deserialize(deserializer)?;
    if value > u8::MAX as usize {
        return Err(de::Error::custom(format!(
            "max_morses must be between 0 and 255, got {value}"
        )));
    }
    Ok(value)
}

/// The profile index is a `u8` in `KeyAction::TapHold` and an index with no
/// table entry means "use the default profile", so the table may never cover
/// the full `u8` range: capacity ≤ 255 keeps at least one index always vacant.
fn check_max_morse_profiles<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value = Deserialize::deserialize(deserializer)?;
    if value > 255 {
        panic!("❌ Parse `keyboard.toml` error: max_morse_profiles must be between 0 and 255, got {value}");
    }
    Ok(value)
}

fn check_max_patterns_per_key<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value = Deserialize::deserialize(deserializer)?;
    if !(4..=65536).contains(&value) {
        return Err(de::Error::custom(format!(
            "max_patterns_per_key must be between 4 and 65536, got {value}"
        )));
    }
    Ok(value)
}

fn check_max_forks<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value = Deserialize::deserialize(deserializer)?;
    if value > u8::MAX as usize {
        return Err(de::Error::custom(format!(
            "max_forks must be between 0 and 255, got {value}"
        )));
    }
    Ok(value)
}

fn check_max_active_stickies<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value = Deserialize::deserialize(deserializer)?;
    if !(1..=255).contains(&value) {
        return Err(de::Error::custom(format!(
            "max_active_stickies must be between 1 and 255, got {value}"
        )));
    }
    Ok(value)
}

impl Default for RmkConstantsConfig {
    fn default() -> Self {
        Self {
            max_custom_message_size: 241,
            max_combos: 8,
            max_combo_keys: 4,
            max_forks: 8,
            max_morses: 8,
            max_morse_profiles: 16,
            max_patterns_per_key: 8,
            max_macros: 32,
            macro_space_size: 256,
            debounce_time: 20,
            matrix_scan_interval_us: 100,
            report_channel_size: 16,
            vial_channel_size: 4,
            flash_channel_size: 4,
            num_split_peripherals: 0,
            num_ble_profiles: 3,
            split_central_sleep_timeout_seconds: 0,
            max_auto_mouse_layers: None,
            max_sticky_profiles: None,
            max_active_stickies: resolved::behavior::DEFAULT_MAX_ACTIVE_STICKIES,
            max_key_group_items: 16,
            key_group_pool_size: None,
            rynk_buffer_size: 488,
            dongle_pairing_window_secs: 30,
        }
    }
}

/// Event channel configuration for a single event type
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventChannelConfig {
    /// Channel buffer size
    pub channel_size: usize,
    /// Number of publishers
    pub pubs: usize,
    /// Number of subscribers
    pub subs: usize,
}

impl Default for EventChannelConfig {
    fn default() -> Self {
        Self {
            channel_size: 1,
            pubs: 1,
            subs: 1,
        }
    }
}

/// Configuration for a retained state event (`#[event(state)]`), which keeps
/// only its latest value and has no queue capacity or publisher slot limit.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventSubsConfig {
    /// Number of subscribers
    pub subs: usize,
}

/// Macro to define EventConfig and related code without repetition
macro_rules! define_event_config {
    (state: $($state:ident),+ $(,)?; $($field:ident),* $(,)?) => {
        /// Event configuration for all controller events
        /// Default values are loaded from event_default.toml
        #[derive(Clone, Debug, Deserialize)]
        #[serde(deny_unknown_fields, default)]
        pub(crate) struct EventConfig {
            $(pub $state: EventSubsConfig,)+
            $(pub $field: EventChannelConfig,)*
        }

        /// Cached default EventConfig parsed from event_default.toml
        static EVENT_CONFIG_DEFAULTS: std::sync::LazyLock<EventConfig> = std::sync::LazyLock::new(|| {
            #[derive(Deserialize)]
            struct Inner { $($state: EventSubsConfig,)+ $($field: EventChannelConfig,)* }
            #[derive(Deserialize)]
            struct Wrapper { event: Inner }
            let w: Wrapper = toml::from_str(EVENT_DEFAULT_CONFIG).expect("Failed to parse event_default.toml");
            EventConfig { $($state: w.event.$state,)+ $($field: w.event.$field,)* }
        });

        impl Default for EventConfig {
            fn default() -> Self {
                EVENT_CONFIG_DEFAULTS.clone()
            }
        }

        impl EventConfig {
            fn into_channels(self) -> Vec<EventChannel> {
                vec![
                    $(EventChannel {
                        name: stringify!($state).to_string(),
                        channel_size: None,
                        pubs: None,
                        subs: self.$state.subs,
                    },)+
                    $(EventChannel {
                        name: stringify!($field).to_string(),
                        channel_size: Some(self.$field.channel_size),
                        pubs: Some(self.$field.pubs),
                        subs: self.$field.subs,
                    },)*
                ]
            }
        }
    };
}

define_event_config!(
    // Retained state events (Watch: subs only)
    state:
        active_layer,
        wpm,
        led_indicator,
        sleep_state,
        battery_status,
        central_connected,
        dongle_state;
    // Connection events
    connection_status_change,
    // Input events
    modifier,
    keyboard,
    // Power events
    battery_adc,
    charging_state,
    // Pointing device events
    pointing,
    touch,
    // Split events
    peripheral_connected,
    peripheral_battery,
    clear_peer,
    // DFU events
    dfu_status,
    dfu_cmd,
    // Action events
    action,
    // Application-defined messages
    custom_message,
    custom_message_out,
);

/// The `[layout]` section: the physical key arrangement plus the rendered layout.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(unused)]
pub(crate) struct LayoutTomlConfig {
    pub rows: u8,
    pub cols: u8,
    /// The physical arrangement: an ordered map of `(row,col)` positions with
    /// optional hand, shape (`@2u`), gaps (`[1.5]`), row-steps (`[y=]`), and
    /// encoders (`(e,0)`). Its order also defines the order of `[[keymap.layer]]`.
    pub map: Option<String>,
    // Rendered-layout fields.
    pub default_variant: Option<String>,
    pub shapes: Option<HashMap<String, ShapeToml>>,
    pub variant: Option<Vec<VariantToml>>,
}

/// A named shape from `[layout.shapes]`. Every field optional; widths/
/// heights default to 1u, nudges/rotation to 0, and `w2/h2/x2/y2` are an
/// optional second rectangle for L-shaped caps.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShapeToml {
    pub w: Option<f32>,
    pub h: Option<f32>,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub r: Option<f32>,
    pub w2: Option<f32>,
    pub h2: Option<f32>,
    pub x2: Option<f32>,
    pub y2: Option<f32>,
}

/// One `[[layout.variant]]` render overlay: reshape some keys, hide others.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VariantToml {
    pub name: String,
    pub shapes: Option<HashMap<String, String>>,
    pub hidden: Option<Vec<String>>,
}

/// The `[keymap]` section: layer count plus the per-layer key actions.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(unused)]
pub(crate) struct KeymapTomlConfig {
    /// Total layer count. Optional — defaults to the number of `[[keymap.layer]]`
    /// blocks; set it larger to reserve extra empty layers (e.g. for Vial/Rynk).
    pub layers: Option<u8>,
    /// Per-layer key actions: `[[keymap.layer]]`.
    #[serde(default)]
    pub layer: Vec<LayerTomlConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(unused)]
pub(crate) struct LayerTomlConfig {
    pub name: Option<String>,
    pub keys: String,
    pub encoders: Option<Vec<[String; 2]>>,
}

/// Configurations for keyboard info
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyboardInfo {
    /// Keyboard name
    pub name: String,
    /// Vender id
    pub vendor_id: u16,
    /// Product id
    pub product_id: u16,
    /// Preserve the TOML type to reject implicit integer conversions.
    pub device_version: Option<toml::Value>,
    /// Manufacturer
    pub manufacturer: Option<String>,
    /// Product name, if not set, it will use `name` as default
    pub product_name: Option<String>,
    /// Serial number
    pub serial_number: Option<String>,
    /// Board name(if a supported board is used)
    pub board: Option<String>,
    /// Chip model
    pub chip: Option<String>,
    /// enable usb
    #[serde(default)]
    pub usb_enable: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub enum MatrixType {
    #[default]
    #[serde(rename = "normal")]
    Normal,
    #[serde(rename = "direct_pin")]
    DirectPin,
    /// A normal matrix whose pressed keys the nRF52840 samples in hardware with PWM, timers and PPI, so the CPU
    /// sleeps while up to three keys are held. col2row only, with the `async_matrix` feature.
    #[serde(rename = "ppi")]
    Ppi,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DebouncerType {
    #[default]
    Default,
    Fast,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MatrixConfig {
    pub matrix_type: MatrixType,
    pub row_pins: Option<Vec<String>>,
    pub col_pins: Option<Vec<String>>,
    pub direct_pins: Option<Vec<Vec<String>>>,
    pub direct_pin_low_active: bool,
    pub row2col: bool,
    pub debouncer: DebouncerType,
    pub bootmagic: Option<(u8, u8)>,
    /// The channels of `matrix_type = "ppi"`, for firmware whose own code uses the default ones.
    pub ppi: Option<PpiConfig>,
}

impl Default for MatrixConfig {
    fn default() -> Self {
        Self {
            matrix_type: MatrixType::default(),
            row_pins: None,
            col_pins: None,
            direct_pins: None,
            direct_pin_low_active: true,
            row2col: false,
            debouncer: DebouncerType::default(),
            bootmagic: None,
            ppi: None,
        }
    }
}

/// The channels `matrix_type = "ppi"` takes besides RTC2, PWM0 and TIMER1 to TIMER4, by number.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PpiConfig {
    /// 13 PPI channels, of 0–16: the BLE stack owns the others.
    pub ppi_channels: Vec<u8>,
    /// 3 PPI channel groups, of 0–5: one for each output pin with a pressed key.
    pub ppi_groups: Vec<u8>,
    /// 3 GPIOTE channels, of 0–7: one senses each input pin with a pressed key.
    pub gpiote_channels: Vec<u8>,
}

impl Default for PpiConfig {
    fn default() -> Self {
        Self {
            ppi_channels: (0..=12).collect(),
            ppi_groups: vec![0, 1, 2],
            gpiote_channels: vec![0, 1, 2],
        }
    }
}

/// Which `[storage]` keys the user explicitly set while `[dfu]` is enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DfuStorageConflict {
    pub start_addr_set: bool,
    pub num_sectors_set: bool,
}

/// Config for storage
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StorageConfig {
    /// Start address of local storage, MUST BE start of a sector.
    /// If start_addr is set to 0(this is the default value), the last `num_sectors` sectors will be used.
    pub start_addr: Option<usize>,
    // Number of sectors used for storage, >= 2.
    pub num_sectors: Option<u8>,
    pub enabled: bool,
    // Clear on the storage at reboot, set this to true if you want to reset the keymap
    pub clear_storage: bool,
    // Clear on the layout at reboot, set this to true if you want to reset the layout
    pub clear_layout: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            start_addr: None,
            num_sectors: None,
            enabled: true,
            clear_storage: false,
            clear_layout: false,
        }
    }
}

/// Config for DFU (embassy-boot).
///
/// Offsets come from `rmk-memory.x` linker symbols. This section only
/// configures DFU behaviour (LED, unlock keys).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DfuTomlConfig {
    /// Optional DFU activity LED pin, e.g. `"PIN_16"`. When set, the LED
    /// is lit while a DFU download is in progress.
    pub led: Option<String>,
    /// Unlock keys for DFU lock (optional)
    pub unlock_keys: Option<Vec<[u8; 2]>>,
    /// External SPI flash configuration for DFU (optional).
    /// When set, firmware is written to external flash instead of the
    /// internal DFU partition.
    pub external_flash: Option<ExternalFlashTomlConfig>,
}

/// Driver for an external SPI NOR flash chip used as DFU partition.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalFlashDriver {
    /// Built-in W25Q driver (JEDEC-standard commands).
    #[default]
    W25q,
    /// User-provided driver, initialized via `init_fn`.
    Custom,
}

/// TOML configuration for external SPI flash used as DFU partition.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalFlashTomlConfig {
    /// Flash chip driver. Supports `"w25q"` (built-in) or `"custom"`.
    pub driver: ExternalFlashDriver,
    /// Total flash size in bytes (e.g. 8388608 for 8 MB).
    pub flash_size: u32,
    /// Size of the DFU download partition in bytes when it is smaller than the
    /// whole flash chip (e.g. `2097152` for a 2 MB partition on an 8 MB chip).
    /// Defaults to the full [`flash_size`](Self::flash_size) when unset.
    pub dfu_partition_size: Option<u32>,
    /// Path to a user-defined init function.
    /// Required when `driver = "custom"`. The function must have signature:
    /// `fn init(spi: impl SpiBus, cs: impl OutputPin, flash_size: u32) -> impl NorFlash`.
    pub init_fn: Option<String>,
    /// SPI bus configuration.
    pub spi: SpiConfig,
}

#[serde_inline_default]
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BleConfig {
    pub enabled: bool,
    pub default_tx_power: Option<i8>,
    #[serde_inline_default(BleConfig::default().use_2m_phy)]
    pub use_2m_phy: bool,
    /// Append each host profile's number to its advertising and GATT names; requires `ext_adv`.
    #[serde(default)]
    pub profile_name_suffix: bool,
    /// Simultaneous BLE host and dongle connections; 1 by default.
    pub max_connections: Option<usize>,
    #[serde(default)]
    pub passkey_entry: bool,
    pub passkey_entry_timeout: Option<u32>,
}

impl Default for BleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_tx_power: None,
            use_2m_phy: true,
            profile_name_suffix: false,
            max_connections: None,
            passkey_entry: false,
            passkey_entry_timeout: None,
        }
    }
}

/// Default passkey entry timeout in seconds.
pub const DEFAULT_PASSKEY_ENTRY_TIMEOUT_SECS: u32 = 120;

/// Minimum passkey entry timeout in seconds.
pub const MIN_PASSKEY_ENTRY_TIMEOUT_SECS: u32 = 30;

/// nRF52840 DCDC REG0 output voltage
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub enum DcdcReg0Voltage {
    #[serde(rename = "3V3")]
    V3_3,
    #[serde(rename = "1V8")]
    V1_8,
}

/// Config for chip-specific settings
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChipConfig {
    /// DCDC regulator 0 enabled (for nrf52840)
    pub dcdc_reg0: bool,
    /// DCDC regulator 1 enabled (for nrf52840, nrf52833)
    pub dcdc_reg1: bool,
    /// DCDC regulator 0 voltage (for nrf52840)
    pub dcdc_reg0_voltage: Option<DcdcReg0Voltage>,
}

impl Default for ChipConfig {
    fn default() -> Self {
        Self {
            dcdc_reg0: true,
            dcdc_reg1: true,
            dcdc_reg0_voltage: None,
        }
    }
}

/// Config for lights
#[derive(Clone, Default, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightConfig {
    pub capslock: Option<PinConfig>,
    pub scrolllock: Option<PinConfig>,
    pub numslock: Option<PinConfig>,
}

/// Config for a single pin
#[derive(Clone, Default, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinConfig {
    pub pin: String,
    pub low_active: bool,
}

/// Configurations for dependencies
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DependencyConfig {
    /// Enable defmt log or not
    pub defmt_log: bool,
}

impl Default for DependencyConfig {
    fn default() -> Self {
        Self { defmt_log: true }
    }
}

/// Intermediate resolved keymap grid (rows/cols/layers + per-layer actions).
/// Built once by `get_keymap_config` and unpacked into `Keymap`; never (de)serialized.
pub(crate) struct KeymapConfig {
    pub rows: u8,
    pub cols: u8,
    pub layers: u8,
    pub keymap: Vec<Vec<Vec<String>>>,
    pub encoder_map: Vec<Vec<[String; 2]>>, // Empty if there are no encoders or not configured
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyInfo {
    pub hand: char, // 'L' or 'R' or other chars
}

/// Configurations for actions behavior
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BehaviorConfig {
    pub mouse_key: Option<resolved::behavior::MouseKey>,
    pub tri_layer: Option<TriLayerConfig>,
    pub sticky_key: StickyKeyConfig,
    pub combo: Option<CombosConfig>,
    #[serde(alias = "macro")]
    pub macros: Option<MacrosConfig>,
    pub fork: Option<ForksConfig>,
    pub morse: Option<MorsesConfig>,
    pub auto_mouse_layer: Option<Vec<AutoMouseLayerConfig>>,
}

/// Configurations for auto mouse layer
///
/// When motion is detected from a pointing device (e.g. PMW3610), the
/// specified `target_layer` is activated. The layer stays active until
/// `timeout` has elapsed without further motion, then it is deactivated.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AutoMouseLayerConfig {
    /// Pointing device id this entry applies to. When omitted, the entry acts as
    /// a fallback for events whose `device_id` matches no other entry.
    pub device_id: Option<u8>,
    /// Layer index to activate on cursor motion
    pub target_layer: u8,
    /// Idle time after the last cursor motion before the layer is deactivated
    /// (e.g. `"500ms"` or `"2s"`).
    pub timeout: Option<DurationMillis>,
    /// Minimum absolute axis delta required to be considered as motion.
    /// Defaults to `1` (any motion). Helpful to filter out sensor noise.
    pub threshold: Option<u16>,
    /// When `true`, pressing a key outside `deactivate_except` deactivates `target_layer` immediately.
    #[serde(default)]
    pub deactivate_on_key: bool,
    /// Key group entries (built-in groups, actions, or `(row, col)` positions) spared when `deactivate_on_key` is set.
    /// Defaults to `["Mouse"]`.
    pub deactivate_except: Option<Vec<String>>,
    /// When `true`, key presses that do NOT deactivate `target_layer` extend the timeout deadline
    /// (i.e. reset it to now + `timeout`) at the moment the key's action resolves.
    #[serde(default)]
    pub reset_timeout_on_key: bool,
}

/// Per Key configurations profiles for morse, tap-hold, etc.
/// overrides the defaults given in TapHoldConfig
#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MorseProfile {
    pub enable_flow_tap: Option<bool>,

    /// if true, tap-hold key will always send tap action when tapped with the same hand only
    pub unilateral_tap: Option<bool>,

    /// The decision mode of the morse/tap-hold key (only one of permissive_hold, hold_on_other_press and normal_mode can be true)
    /// If none is enabled, inherit the default profile's mode.
    pub permissive_hold: bool,
    pub hold_on_other_press: bool,
    pub normal_mode: bool,

    /// If the key is pressed longer than this, it is accepted as `hold` (in milliseconds)
    pub hold_timeout: Option<DurationMillis>,

    /// The time elapsed from the last release of a key is longer than this, it will break the morse pattern (in milliseconds)
    pub gap_timeout: Option<DurationMillis>,

    pub quick_tap_timeout: Option<DurationMillis>,
}

/// Configurations for tri layer
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TriLayerConfig {
    pub upper: u8,
    pub lower: u8,
    pub adjust: u8,
}

/// Configurations for sticky keys (`SK`, `OSM`, `OSL`)
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StickyKeyConfig {
    pub release_on: Option<Vec<String>>,
    pub ignore: Option<Vec<String>>,
    pub wait_timeout: Option<DurationMillis>,
    pub hold_timeout: Option<DurationMillis>,
    pub profiles: BTreeMap<String, StickyProfile>,
}

/// Per-profile overrides under `[behavior.sticky_key.profiles.<name>]`.
/// Omitted fields inherit from `[behavior.sticky_key]`; supplied arrays replace inherited arrays.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StickyProfile {
    pub release_on: Option<Vec<String>>,
    pub ignore: Option<Vec<String>>,
    pub wait_timeout: Option<DurationMillis>,
    pub hold_timeout: Option<DurationMillis>,
}

/// Configurations for combos
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CombosConfig {
    #[serde(default)]
    pub combos: Vec<ComboConfig>,
    pub timeout: Option<DurationMillis>,
    pub prior_idle_time: Option<DurationMillis>,
}

/// Configurations for combo
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComboConfig {
    pub actions: Vec<String>,
    pub output: String,
    pub layer: Option<u8>,
}

/// Configurations for macros
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MacrosConfig {
    pub macros: Vec<MacroConfig>,
}

/// Configurations for macro
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MacroConfig {
    pub operations: Vec<MacroOperation>,
}

/// Macro operations (TOML deserialization type — resolved equivalent is in `resolved::behavior`)
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "lowercase")]
pub(crate) enum MacroOperation {
    Tap {
        keycode: String,
    },
    Down {
        keycode: String,
    },
    Up {
        keycode: String,
    },
    Delay {
        duration: DurationMillis,
    },
    Text {
        text: String,
    },
    /// The ops before it run on the macro key's press, the ops after it on its release
    #[serde(rename = "pause_for_release")]
    PauseForRelease,
}

/// Configurations for forks
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForksConfig {
    pub forks: Vec<ForkConfig>,
}

/// Configurations for fork
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForkConfig {
    pub trigger: ForkTrigger,
    pub negative_output: Option<String>,
    pub positive_output: Option<String>,
    pub match_any: Option<String>,
    pub match_none: Option<String>,
    pub kept_modifiers: Option<String>,
    #[serde(default)]
    pub bindable: bool,
    pub layers: Option<Vec<u8>>,
}

/// One trigger key, or a list of them.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum ForkTrigger {
    One(String),
    Many(Vec<String>),
}

impl ForkTrigger {
    pub(crate) fn keys(&self) -> &[String] {
        match self {
            Self::One(key) => std::slice::from_ref(key),
            Self::Many(keys) => keys,
        }
    }
}

/// Configurations for morse keys
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MorsesConfig {
    pub enable_flow_tap: bool,
    /// used in permissive_hold mode
    pub prior_idle_time: Option<DurationMillis>,

    /// if true, tap-hold key will always send tap action when tapped with the same hand only
    pub unilateral_tap: Option<bool>,

    /// The decision mode of the morse/tap-hold key (only one of permissive_hold, hold_on_other_press and normal_mode can be true)
    /// if none of them is given, normal mode will be the default
    pub permissive_hold: bool,
    pub hold_on_other_press: bool,
    pub normal_mode: bool,

    /// If the key is pressed longer than this, it is accepted as `hold` (in milliseconds)
    pub hold_timeout: Option<DurationMillis>,

    /// The time elapsed from the last release of a key is longer than this, it will break the morse pattern (in milliseconds)
    pub gap_timeout: Option<DurationMillis>,

    pub quick_tap_timeout: Option<DurationMillis>,

    /// these can be used to overrides the defaults given above
    pub profiles: Option<HashMap<String, MorseProfile>>,

    /// the definition of morse / tap dance keys
    pub morses: Option<Vec<MorseConfig>>,
}

/// Configurations for morse
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MorseConfig {
    // name of morse profile (to address BehaviorConfig::morse.profiles[self.profile])
    pub profile: Option<String>,

    pub tap: Option<String>,
    pub hold: Option<String>,
    pub hold_after_tap: Option<String>,
    pub double_tap: Option<String>,
    /// Array of tap actions for each tap count (0-indexed)
    pub tap_actions: Option<Vec<String>>,
    /// Array of hold actions for each tap count (0-indexed)
    pub hold_actions: Option<Vec<String>>,
    /// Array of morse patter->action pairs  count (0-indexed)
    pub morse_actions: Option<Vec<MorseActionPair>>,
}

/// Configurations for morse action pairs
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MorseActionPair {
    pub pattern: String, // for example morse code of "B": "-..." or "_..." or "1000"
    pub action: String,  // "B"
}

/// Split connection transport
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SplitConnection {
    #[default]
    Ble,
    Serial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitSide {
    Left,
    Right,
}

/// Configurations for split keyboards
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitConfig {
    pub connection: SplitConnection,
    /// Physical side of the central for left/right BLE battery reporting.
    pub central_side: Option<SplitSide>,
    pub central: SplitBoardConfig,
    pub peripheral: Vec<SplitBoardConfig>,
}

/// DFU update policy for split peripherals.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePolicy {
    /// Only flash when the firmware hash differs (default).
    #[default]
    #[serde(alias = "MatchHash")]
    MatchHash,
    /// Always flash, regardless of the current firmware.
    #[serde(alias = "force")]
    Force,
}

/// Configurations for each split board
///
/// The transport field must match `split.connection`: `serial` is required for
/// serial splits and forbidden for BLE splits; `ble_addr` is optional for BLE
/// splits (dongle setups omit it) and forbidden for serial splits.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitBoardConfig {
    /// Row number of the split board
    pub rows: usize,
    /// Col number of the split board
    pub cols: usize,
    /// Row offset of the split board
    pub row_offset: usize,
    /// Col offset of the split board
    pub col_offset: usize,
    /// Ble address
    pub ble_addr: Option<[u8; 6]>,
    /// Serial config, the vector length should be 1 for peripheral
    pub serial: Option<Vec<SerialConfig>>,
    /// Matrix config for the split
    pub matrix: MatrixConfig,
    /// Input device config for the split
    pub input_device: Option<InputDeviceConfig>,
    /// Display config for the split board
    pub display: Option<DisplayConfig>,
    /// Battery inputs local to this split board.
    pub battery: Option<BatteryTomlConfig>,
    /// Output Pin config for the split
    pub output: Option<Vec<OutputConfig>>,
    /// DFU config for this split board.
    ///
    /// When set, it completely replaces the global [`dfu`](Self::dfu)
    /// section for this side. A side without its own `[dfu]` section falls
    /// back to the global one. This allows e.g. only the central to use an
    /// external SPI flash (`[dfu.external_flash]`) while the peripheral
    /// keeps an internal DFU partition, or different SPI pins per board.
    pub dfu: Option<DfuTomlConfig>,
    /// Path to the peripheral firmware binary for automatic dfu_split update.
    /// Relative to the project's `Cargo.toml`.  When set, the generated code
    /// includes the binary with `include_bytes!` and registers it via
    /// [`set_firmware_update_data`](crate::set_firmware_update_data).
    pub firmware: Option<String>,
    /// DFU update policy for this peripheral. `"match_hash"` (default) only
    /// flashes when the firmware differs; `"force"` always flashes.
    pub update_policy: Option<UpdatePolicy>,
}

/// Serial port config
#[serde_inline_default]
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerialConfig {
    /// Actively drive PIO UART RX high at 2 mA (enabled by default).
    #[serde_inline_default(SerialConfig::default().pio_uart_drive_rx_high)]
    pub pio_uart_drive_rx_high: bool,
    pub instance: String,
    pub tx_pin: String,
    pub rx_pin: String,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            pio_uart_drive_rx_high: true,
            instance: String::new(),
            tx_pin: String::new(),
            rx_pin: String::new(),
        }
    }
}

/// Duration in milliseconds
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct DurationMillis(#[serde(deserialize_with = "parse_duration_millis")] pub u64);

const fn default_pointing_report_hz() -> u16 {
    125
}

fn parse_duration_millis<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let input: String = de::Deserialize::deserialize(deserializer)?;
    let num = input.trim_end_matches(|c: char| !c.is_numeric());
    let unit = &input[num.len()..];
    let num: u64 = num.parse().map_err(|_| {
        de::Error::custom(format!(
            "Invalid number \"{num}\" in duration: number part must be a u64"
        ))
    })?;

    match unit {
        "s" => num
            .checked_mul(1000)
            .ok_or_else(|| de::Error::custom("duration in milliseconds is too large")),
        "ms" => Ok(num),
        other => Err(de::Error::custom(format!(
            "Invalid duration unit \"{other}\": unit part must be either \"s\" or \"ms\""
        ))),
    }
}

/// Configuration for host tools
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct HostConfig {
    /// Whether Vial is enabled
    pub vial_enabled: bool,
    /// Whether the RMK-native Rynk protocol is enabled. Mutually exclusive
    /// with `vial_enabled` (the underlying Cargo features conflict).
    pub rynk_enabled: bool,
    /// Physical keys (row, col) held simultaneously to unlock (optional).
    /// Shared by the Vial lock and the Rynk lock gate.
    pub unlock_keys: Option<Vec<[u8; 2]>>,
    /// Start (and stay) unlocked, bypassing the unlock-key combo (default:
    /// false). Renamed from `vial_insecure`; the old name still parses.
    #[serde(alias = "vial_insecure")]
    pub insecure: bool,
    /// Move the Rynk config-write tier (`SetKeyAction`, `SetMacro`, …) into the
    /// locked set, so writes also require unlock (default: false).
    pub write_requires_unlock: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            vial_enabled: true,
            rynk_enabled: false,
            unlock_keys: None,
            insecure: false,
            write_requires_unlock: false,
        }
    }
}

/// Configurations for input devices
///
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputDeviceConfig {
    pub encoder: Option<Vec<EncoderConfig>>,
    pub pointing: Option<Vec<PointingDeviceConfig>>,
    pub joystick: Option<Vec<JoystickConfig>>,
    pub pmw3610: Option<Vec<Pmw3610Config>>,
    pub pmw33xx: Option<Vec<Pmw33xxConfig>>,
    pub iqs5xx: Option<Vec<Iqs5xxConfig>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoystickConfig {
    // Name of the joystick
    pub name: String,
    /// Device id used to match this joystick with its JoystickProcessor.
    /// If omitted, ids are assigned sequentially starting from 0.
    pub id: Option<u8>,
    // Pin a of the joystick
    pub pin_x: String,
    // Pin b of the joystick
    pub pin_y: String,
    // Pin z of the joystick
    pub pin_z: String,
    pub transform: Vec<Vec<i16>>,
    pub bias: Vec<i16>,
    pub resolution: u16,
}

impl JoystickConfig {
    /// An omitted ID is the joystick's index on its own board.
    pub fn device_id(&self, index: usize) -> u8 {
        self.id.unwrap_or(index as u8)
    }
}

/// PMW3610 optical mouse sensor configuration
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pmw3610Config {
    /// Name of the sensor (used for variable naming)
    pub name: String,
    /// id of the device
    pub id: Option<u8>,
    /// SPI pins
    pub spi: SpiConfig,
    /// Optional motion interrupt pin
    pub motion: Option<String>,
    /// CPI resolution (200-3200, step 200). Optional, uses sensor default if not set.
    pub cpi: Option<u16>,
    /// Invert X axis
    #[serde(default)]
    pub invert_x: bool,
    /// Invert Y axis
    #[serde(default)]
    pub invert_y: bool,
    /// Swap X and Y axes
    #[serde(default)]
    pub swap_xy: bool,
    /// Force awake mode (disable power saving)
    #[serde(default)]
    pub force_awake: bool,
    /// Enable smart mode for better tracking on shiny surfaces
    #[serde(default)]
    pub smart_mode: bool,
    /// Report rate (Hz). Motion will be accumulated and emitted at this rate.
    #[serde(default = "default_pointing_report_hz")]
    pub report_hz: u16,
    #[serde(default)]
    pub proc_invert_x: bool,
    /// Invert Y axis
    #[serde(default)]
    pub proc_invert_y: bool,
    /// Swap X and Y axes
    #[serde(default)]
    pub proc_swap_xy: bool,
    /// Cursor acceleration in the PointingProcessor. Off unless configured.
    pub acceleration: Option<PointingAccelerationConfig>,
    /// Scroll-mode acceleration in the PointingProcessor. Off unless configured.
    pub scroll_acceleration: Option<PointingAccelerationConfig>,
}

/// Pointer acceleration for cursor or scroll mode: motion faster than `from` is scaled up in
/// proportion to its speed, up to `max`; slower motion passes unchanged.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointingAccelerationConfig {
    /// Speed where acceleration starts, in sensor counts per second.
    pub from: u16,
    /// The most motion is scaled up, in percent (250 = 2.5×).
    pub max: u16,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Pmw33xxType {
    #[default]
    PMW3360,
    PMW3389,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pmw33xxConfig {
    // Name of the sensor (used for variable naming)
    pub name: String,
    // id of the device
    pub id: Option<u8>,
    // Sensor Type (3360 or 3389)
    pub sensor_type: Pmw33xxType,
    // SPI pins
    pub spi: SpiConfig,
    // Optional motion interrupt pin
    pub motion: Option<String>,
    // CPI resolution (100-12000, step 100).Optional, uses sensor default 1600 if not set.
    pub cpi: Option<u16>,
    // Rotational transform angle (-127 to 127) Optional, uses sensor default 0 if not set.
    pub rot_trans_angle: Option<i8>,
    // liftoff distance. Optional, uses sensor default 0 if not set.
    pub liftoff_dist: Option<u8>,
    // Invert X axis
    #[serde(default)]
    pub proc_invert_x: bool,
    // Invert Y axis
    #[serde(default)]
    pub proc_invert_y: bool,
    // Swap X and Y axes
    #[serde(default)]
    pub proc_swap_xy: bool,
    /// Cursor acceleration in the PointingProcessor. Off unless configured.
    pub acceleration: Option<PointingAccelerationConfig>,
    /// Scroll-mode acceleration in the PointingProcessor. Off unless configured.
    pub scroll_acceleration: Option<PointingAccelerationConfig>,
    /// Report rate (Hz). Motion will be accumulated and emitted at this rate.
    #[serde(default = "default_pointing_report_hz")]
    pub report_hz: u16,
}

/// Azoteq IQS5xx trackpad configuration.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Iqs5xxConfig {
    /// Name of the trackpad (used for variable naming).
    pub name: String,
    /// RMK pointing-device id (0-255). Defaults to 0.
    pub id: Option<u8>,
    /// I²C bus the trackpad is connected to. The bus is dedicated to this
    /// device — sharing with other I²C peripherals (e.g. an OLED) is not yet
    /// supported via TOML.
    pub i2c: Iqs5xxI2cConfig,
    /// Optional `RDY` pin. Strongly recommended; without it the driver falls
    /// back to timed polling and may stall the bus through clock-stretching.
    pub rdy: Option<String>,
    /// Invert X in the PointingProcessor.
    #[serde(default)]
    pub proc_invert_x: bool,
    /// Invert Y in the PointingProcessor.
    #[serde(default)]
    pub proc_invert_y: bool,
    /// Swap X and Y in the PointingProcessor.
    #[serde(default)]
    pub proc_swap_xy: bool,
    /// Cursor acceleration in the PointingProcessor. Off unless configured.
    pub acceleration: Option<PointingAccelerationConfig>,
    /// Scroll-mode acceleration in the PointingProcessor. Off unless configured.
    pub scroll_acceleration: Option<PointingAccelerationConfig>,
}

/// I²C bus configuration for the IQS5xx. Distinct from the generic `I2cConfig`
/// because the IQS5xx address is fixed (`0x74` by default; can be reprogrammed
/// at the IC, but not at runtime — exposing it would be misleading).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Iqs5xxI2cConfig {
    pub instance: String,
    pub sda: String,
    pub scl: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncoderConfig {
    // Pin a of the encoder
    pub pin_a: String,
    // Pin b of the encoder
    pub pin_b: String,
    // Phase is the working mode of the rotary encoders.
    // Available mode:
    // - default: resolution = 1
    // - e8h7: phase table tuned for E8H7 encoders
    // - resolution: customized resolution with optional direction reversal
    //   A typical [EC11 encoder](https://tech.alpsalpine.com/cms.media/product_catalog_ec_01_ec11e_en_611f078659.pdf)'s resolution is 2
    //   In resolution mode, you can also specify the number of detent and pulses, the resolution will be calculated by `pulse * 4 / detent`
    #[serde(default)]
    pub phase: EncoderPhase,
    // Resolution
    pub resolution: Option<EncoderResolution>,
    // The number of detent
    pub detent: Option<u8>,
    // The number of pulse
    pub pulse: Option<u8>,
    // Whether the direction of the rotary encoder is reversed.
    #[serde(default)]
    pub reverse: bool,
    // Use MCU's internal pull-up resistor or not, defaults to false, the external pull-up resistor is needed
    #[serde(default)]
    pub internal_pullup: bool,
    // Debounce interval in milliseconds. Suppresses spurious events from mechanical contact bounce.
    // Defaults to 0 (disabled) if not specified.
    pub debounce_ms: Option<u16>,
}

/// Rotary encoder phase (decoding) mode
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPhase {
    #[default]
    Default,
    E8h7,
    Resolution,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, untagged)]
pub enum EncoderResolution {
    Value(u8),
    Derived { detent: u8, pulse: u8 },
}

impl EncoderResolution {
    /// Resolve the configured resolution to a pulse threshold in `1..=127`.
    pub fn resolve(&self) -> Result<u8, String> {
        let value = match *self {
            Self::Value(r) => u16::from(r),
            Self::Derived { detent, pulse } => (u16::from(pulse) * 4).checked_div(u16::from(detent)).unwrap_or(0),
        };
        if !(1..=127).contains(&value) {
            return Err(format!(
                "keyboard.toml: encoder resolution must be between 1 and 127, got {self:?}"
            ));
        }
        Ok(value as u8)
    }
}

impl Default for EncoderResolution {
    fn default() -> Self {
        Self::Value(4)
    }
}

/// Pointing device config
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointingDeviceConfig {
    pub interface: Option<CommunicationProtocol>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommunicationProtocol {
    I2c(I2cConfig),
    Spi(SpiConfig),
}

/// SPI config
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpiConfig {
    pub instance: String,
    pub sck: String,
    pub mosi: String,
    pub miso: String,
    pub cs: Option<String>,
    pub cpi: Option<u32>,
    pub tx_dma: Option<String>,
    pub rx_dma: Option<String>,
}

/// I2C config
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct I2cConfig {
    pub instance: String,
    pub sda: String,
    pub scl: String,
    /// 7-bit I2C address. Defaults to 0x3C when omitted.
    #[serde(default = "default_i2c_address")]
    pub address: u8,
    pub tx_dma: Option<String>,
    pub rx_dma: Option<String>,
    pub tx_dma_irq: Option<String>,
    pub rx_dma_irq: Option<String>,
    pub event_irq: Option<String>,
    pub error_irq: Option<String>,
}

const fn default_i2c_address() -> u8 {
    0x3C
}

/// Display driver type
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayDriver {
    Ssd1306,
    Sh1106,
    Sh1107,
    Sh1108,
    Ssd1309,
}

/// Display configuration
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayConfig {
    pub driver: DisplayDriver,
    pub protocol: CommunicationProtocol,
    pub size: String,
    #[serde(default)]
    pub rotation: u16,
    pub renderer: Option<String>,
    /// Poll interval in milliseconds for periodic redraws (animations).
    /// When absent, polling is disabled — the display only redraws on events.
    pub render_interval: Option<u64>,
    /// Minimum time in milliseconds between event-driven renders.
    /// Prevents the display from being hammered by rapid events. Default: 10 ms.
    pub min_render_interval: Option<u64>,
}

/// Configuration for an output pin
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputConfig {
    pub pin: String,
    #[serde(default)]
    pub low_active: bool,
    #[serde(default)]
    pub initial_state_active: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_config_default_values() {
        let config = EventConfig::default();

        // Check some key default values from event_default.toml
        assert_eq!(config.keyboard.channel_size, 16);
        assert_eq!(config.keyboard.pubs, 4);
        assert_eq!(config.keyboard.subs, 3);

        assert_eq!(config.modifier.channel_size, 8);
        assert_eq!(config.modifier.pubs, 1);
        assert_eq!(config.modifier.subs, 2);

        assert_eq!(config.active_layer.subs, 1);
        assert_eq!(config.led_indicator.subs, 3);
        assert_eq!(config.battery_status.subs, 0);

        assert_eq!(config.pointing.channel_size, 8);
        assert_eq!(config.pointing.subs, 2);

        assert_eq!(config.action.channel_size, 16);
        assert_eq!(config.action.pubs, 1);
        assert_eq!(config.action.subs, 0);
    }

    #[test]
    fn test_event_config_user_override() {
        // Simulate user config that overrides some event settings
        let user_toml = r#"
[event.keyboard]
channel_size = 32
"#;
        // Parse with event defaults first, then user config
        let config: KeyboardTomlConfig = Config::builder()
            .add_source(File::from_str(EVENT_DEFAULT_CONFIG, FileFormat::Toml))
            .add_source(File::from_str(user_toml, FileFormat::Toml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();

        // User-overridden values
        assert_eq!(config.event.keyboard.channel_size, 32);
        assert_eq!(config.event.keyboard.pubs, 4);
        assert_eq!(config.event.keyboard.subs, 3);

        // Non-overridden values should use defaults
        assert_eq!(config.event.modifier.channel_size, 8);
        assert_eq!(config.event.modifier.subs, 2);
        assert_eq!(config.event.active_layer.subs, 1);
    }

    #[test]
    fn macro_space_size_matches_chunk_index_capacity() {
        for size in [0, 32, 256, 1024, 1056, 8160, 8192] {
            let config: KeyboardTomlConfig = toml::from_str(&format!("[rmk]\nmacro_space_size = {size}\n")).unwrap();
            assert_eq!(config.build_constants(&[]).unwrap().macro_space_size, size);
        }
        for size in [31, 33, 8191, 8193, 8224, 65535] {
            let error =
                toml::from_str::<KeyboardTomlConfig>(&format!("[rmk]\nmacro_space_size = {size}\n")).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("macro_space_size must be a multiple of 32 between 0 and 8192")
            );
        }
    }

    #[test]
    fn rmk_count_limits_fit_u8_capability_fields() {
        let ok: KeyboardTomlConfig = toml::from_str(
            r#"
[rmk]
max_combos = 255
max_morses = 255
max_forks = 255
"#,
        )
        .unwrap();
        assert_eq!(ok.rmk.max_combos, 255);
        assert_eq!(ok.rmk.max_morses, 255);
        assert_eq!(ok.rmk.max_forks, 255);

        for (field, message) in [
            ("max_combos", "max_combos must be between 0 and 255"),
            ("max_morses", "max_morses must be between 0 and 255"),
            ("max_forks", "max_forks must be between 0 and 255"),
        ] {
            let toml = format!("[rmk]\n{field} = 256\n");
            let err = toml::from_str::<KeyboardTomlConfig>(&toml).unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
        }
    }

    #[test]
    fn state_events_take_only_subs() {
        let parse = |user_toml: &str| {
            Config::builder()
                .add_source(File::from_str(EVENT_DEFAULT_CONFIG, FileFormat::Toml))
                .add_source(File::from_str(user_toml, FileFormat::Toml))
                .build()
                .unwrap()
                .try_deserialize::<KeyboardTomlConfig>()
        };
        let config = parse("[event.battery_status]\nsubs = 5").unwrap();
        assert_eq!(config.event.battery_status.subs, 5);
        assert!(parse("[event.battery_status]\nchannel_size = 4").is_err());
        assert!(parse("[event.battery_status]\npubs = 2").is_err());
    }

    #[test]
    fn test_event_config_partial_override_with_event_defaults_loader() {
        let user_toml = r#"
[event.keyboard]
subs = 5
"#;
        let path = std::env::temp_dir().join(format!(
            "rmk-event-defaults-loader-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, user_toml).unwrap();

        let config = KeyboardTomlConfig::new_from_toml_path_with_event_defaults(&path);
        std::fs::remove_file(path).unwrap();

        assert_eq!(config.event.keyboard.channel_size, 16);
        assert_eq!(config.event.keyboard.pubs, 4);
        assert_eq!(config.event.keyboard.subs, 5);
    }
}
