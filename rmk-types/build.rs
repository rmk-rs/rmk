use std::path::Path;
use std::{env, fs};

use rmk_config::resolved::BuildConstants;
use rmk_config::{KeyboardTomlConfig, SplitSide, protocol_limits};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=KEYBOARD_TOML_PATH");
    println!("cargo:rerun-if-env-changed=VIAL_JSON_PATH");

    // Load compile-time constants with event defaults, without requiring
    // chip-specific defaults from [keyboard.board]/[keyboard.chip].
    let toml_path = std::env::var("KEYBOARD_TOML_PATH").ok();
    let config: KeyboardTomlConfig = if let Some(toml_path) = &toml_path {
        println!("cargo:rerun-if-changed={toml_path}");
        KeyboardTomlConfig::new_from_toml_path_with_event_defaults(toml_path)
    } else {
        toml::from_str("").expect("Failed to parse empty keyboard config\n")
    };

    // Enabled features drive constant resolution (notably event subscriber counts).
    let active_features = collect_active_features();
    let feature_refs: Vec<&str> = active_features.iter().map(|s| s.as_str()).collect();

    if let Some(conflict) = config.dfu_storage_conflict()
        && active_features.iter().any(|f| f == "_dfu")
    {
        let keys = match (conflict.start_addr_set, conflict.num_sectors_set) {
            (true, true) => "[storage] start_addr and num_sectors",
            (true, false) => "[storage] start_addr",
            (false, true) => "[storage] num_sectors",
            (false, false) => unreachable!(),
        };
        println!(
            "cargo:warning={keys} have no effect while [dfu] is enabled: the storage partition size and position are fixed by the bootloader linker script (rmk-boot build.rs STORAGE_SIZE -> rmk-memory.x, default 8 x 4K = 32K). Change it there and re-flash the bootloader"
        );
    }

    let bc = config
        .build_constants(&feature_refs)
        .unwrap_or_else(|err| panic!("Failed to resolve build constants: {err}"));
    let output = generate_constants(&bc, &config);

    let out_dir = env::var("OUT_DIR").unwrap();
    let dest_path = Path::new(&out_dir).join("constants.rs");
    fs::write(&dest_path, output).expect("Failed to write constants.rs file");
}

fn generate_constants(bc: &BuildConstants, config: &KeyboardTomlConfig) -> String {
    let mut lines = Vec::new();

    // Direct constants
    lines.push(format!("pub const MAX_COMBOS: usize = {};", bc.max_combos));
    lines.push(format!("pub const MAX_COMBO_KEYS: usize = {};", bc.max_combo_keys));
    lines.push(format!("pub const MAX_MACROS: usize = {};", bc.max_macros));
    lines.push(format!(
        "pub const MACRO_CHUNK_SIZE: usize = {};",
        rmk_config::MACRO_CHUNK_SIZE
    ));
    if env::var("CARGO_FEATURE_CUSTOM_MESSAGE").is_ok() {
        lines.push(format!(
            "pub const MAX_CUSTOM_MESSAGE_SIZE: usize = {};",
            bc.max_custom_message_size
        ));
    }
    lines.push(format!("pub const MAX_FORKS: usize = {};", bc.max_forks));
    lines.push(format!("pub const MAX_MATRIX_KEYS: usize = {};", bc.max_matrix_keys));
    lines.push(format!("pub const DEBOUNCE_THRESHOLD: u16 = {};", bc.debounce_time));
    lines.push(format!(
        "pub const MATRIX_SCAN_INTERVAL_US: u32 = {};",
        bc.matrix_scan_interval_us
    ));
    lines.push(format!(
        "pub const REPORT_CHANNEL_SIZE: usize = {};",
        bc.report_channel_size
    ));
    lines.push(format!(
        "pub const VIAL_CHANNEL_SIZE: usize = {};",
        bc.vial_channel_size
    ));
    lines.push(format!(
        "pub const FLASH_CHANNEL_SIZE: usize = {};",
        bc.flash_channel_size
    ));
    lines.push(format!(
        "pub const NUM_SPLIT_PERIPHERALS: usize = {};",
        bc.num_split_peripherals
    ));
    let peripheral_ids = bc
        .split_battery_peripheral_ids
        .iter()
        .map(|id| format!("Peripheral({id})"));
    let battery_ids: Vec<String> = match bc.paired_battery_central_side {
        Some(SplitSide::Left) => vec!["Left".into(), "Right".into()],
        Some(SplitSide::Right) => vec!["Right".into(), "Left".into()],
        None => std::iter::once("Central".into()).chain(peripheral_ids).collect(),
    };
    let battery_names =
        std::iter::once(&bc.central_battery_user_description).chain(&bc.split_battery_peripheral_user_descriptions);
    lines.push(format!(
        "pub const NUM_SPLIT_BATTERY_PERIPHERALS: usize = {};\n\
         pub const BATTERY_BLE_DESCRIPTIONS: [(BleBatteryId, &str); 1 + NUM_SPLIT_BATTERY_PERIPHERALS] = [",
        bc.split_battery_peripheral_ids.len()
    ));
    for (id, name) in battery_ids.into_iter().zip(battery_names) {
        lines.push(format!("    (BleBatteryId::{id}, {name:?}),"));
    }
    lines.push("];".into());
    lines.push(format!(
        "pub const SPLIT_BATTERY_PERIPHERAL_IDS: [usize; NUM_SPLIT_BATTERY_PERIPHERALS] = {:?};",
        bc.split_battery_peripheral_ids
    ));
    lines.push(format!("pub const NUM_BLE_PROFILES: usize = {};", bc.num_ble_profiles));
    lines.push(format!("pub const BLE_USE_2M_PHY: bool = {};", bc.ble_use_2m_phy));
    lines.push(format!(
        "pub const BLE_PROFILE_NAME_SUFFIX: bool = {};",
        bc.ble_profile_name_suffix
    ));
    lines.push(format!(
        "pub const SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS: u32 = {};",
        bc.split_central_sleep_timeout_seconds
    ));
    lines.push(format!(
        "pub const OFF_TIMEOUT_SECONDS: u32 = {};",
        bc.off_timeout_seconds
    ));
    lines.push(format!("pub const SYSTEM_OFF_ENABLED: bool = {};", bc.system_off));
    lines.push(format!("pub const MAX_MORSES: usize = {};", bc.max_morses));
    lines.push(format!(
        "pub const MAX_MORSE_PROFILES: usize = {};",
        bc.max_morse_profiles
    ));
    lines.push(format!(
        "pub const MAX_AUTO_MOUSE_LAYERS: usize = {};",
        bc.max_auto_mouse_layers
    ));
    lines.push(format!(
        "pub const MAX_STICKY_PROFILES: usize = {};",
        bc.max_sticky_profiles
    ));
    lines.push(format!(
        "pub const MAX_ACTIVE_STICKIES: usize = {};",
        bc.max_active_stickies
    ));
    lines.push(format!(
        "pub const DEFAULT_STICKY_WAIT_TIMEOUT_MS: u16 = {};",
        rmk_config::resolved::behavior::DEFAULT_STICKY_WAIT_TIMEOUT_MS
    ));
    lines.push(format!(
        "pub const DEFAULT_STICKY_HOLD_TIMEOUT_MS: u16 = {};",
        rmk_config::resolved::behavior::DEFAULT_STICKY_HOLD_TIMEOUT_MS
    ));
    lines.push(format!(
        "pub const KEY_GROUP_POOL_SIZE: usize = {};",
        bc.key_group_pool_size
    ));
    lines.push(format!(
        "pub const MAX_PATTERNS_PER_KEY: usize = {};",
        bc.max_patterns_per_key
    ));

    // Host uses protocol ceilings; firmware uses keyboard.toml/default capacities.
    let is_host = env::var("CARGO_FEATURE_HOST").is_ok();

    // A host takes every u8 profile index, so it decodes the profile list of any firmware.
    let total_ble_profiles = if is_host {
        u8::MAX as usize + 1
    } else {
        bc.total_ble_profiles
    };
    lines.push(format!("pub const TOTAL_BLE_PROFILES: usize = {total_ble_profiles};"));
    lines.push(format!("pub const NUM_HOST_LINKS: usize = {};", bc.num_host_links));

    // Protocol ceilings — always emitted so rmk-types source code can reference them.
    lines.push(format!(
        "pub const MAX_COMBO_SIZE: usize = {};",
        protocol_limits::MAX_COMBO_SIZE
    ));
    lines.push(format!(
        "pub const MAX_MORSE_SIZE: usize = {};",
        protocol_limits::MAX_MORSE_SIZE
    ));
    lines.push(format!(
        "pub const MAX_MACRO_SPACE_SIZE: usize = {};",
        protocol_limits::MAX_MACRO_SPACE_SIZE
    ));

    if is_host {
        // Host: Vec capacities equal protocol ceilings for wire compatibility with any firmware.
        lines.push(format!(
            "pub const COMBO_SIZE: usize = {};",
            protocol_limits::MAX_COMBO_SIZE
        ));
        lines.push(format!(
            "pub const MORSE_SIZE: usize = {};",
            protocol_limits::MAX_MORSE_SIZE
        ));
        lines.push(format!(
            "pub const MACRO_SPACE_SIZE: usize = {};",
            protocol_limits::MAX_MACRO_SPACE_SIZE
        ));
        lines.push(format!(
            "pub const KEY_GROUP_ITEMS: usize = {};",
            protocol_limits::MAX_KEY_GROUP_ITEMS
        ));
    } else {
        // Firmware: per-item constants from keyboard.toml / defaults.
        lines.push(format!("pub const COMBO_SIZE: usize = {};", bc.max_combo_keys));
        lines.push(format!("pub const MORSE_SIZE: usize = {};", bc.max_patterns_per_key));
        lines.push(format!("pub const MACRO_SPACE_SIZE: usize = {};", bc.macro_space_size));
        lines.push(format!(
            "pub const KEY_GROUP_ITEMS: usize = {};",
            bc.max_key_group_items
        ));
        // Firmware Vec sizes must not exceed protocol ceilings (rynk builds only).
        if env::var("CARGO_FEATURE_RYNK").is_ok() {
            lines.push("const _: () = assert!(COMBO_SIZE <= MAX_COMBO_SIZE, \"firmware COMBO_SIZE exceeds protocol ceiling MAX_COMBO_SIZE\");".to_string());
            lines.push("const _: () = assert!(MORSE_SIZE <= MAX_MORSE_SIZE, \"firmware MORSE_SIZE exceeds protocol ceiling MAX_MORSE_SIZE\");".to_string());
            lines.push("const _: () = assert!(MACRO_SPACE_SIZE <= MAX_MACRO_SPACE_SIZE, \"firmware MACRO_SPACE_SIZE exceeds protocol ceiling MAX_MACRO_SPACE_SIZE\");".to_string());
        }
    }

    // The exact RAM of each rynk frame buffer; the payload budget and bulk
    // capacities derive from it in `protocol::rynk`.
    if env::var("CARGO_FEATURE_RYNK").is_ok() {
        lines.push(format!("pub const RYNK_BUFFER_SIZE: usize = {};", bc.rynk_buffer_size));

        // The physical layout served over `GetLayout`, baked here so that firmware
        // reads it from `RmkConfig::default()`. Empty without a `[layout]` section.
        let blob = config
            .layout()
            .unwrap_or_else(|err| panic!("Failed to resolve the layout blob: {err}"))
            .blob;
        lines.push(format!("pub const LAYOUT_BLOB: &[u8] = b\"{}\";", blob.escape_ascii()));
    }

    // How long one dongle pairing window lasts. It bonds exactly one keyboard,
    // so there is nothing else about the relay to size.
    if env::var("CARGO_FEATURE_DONGLE").is_ok() {
        lines.push(format!(
            "pub const DONGLE_PAIRING_WINDOW_SECS: u32 = {};",
            bc.dongle_pairing_window_secs
        ));
    }

    // Event channels
    for ev in &bc.events {
        let upper = ev.name.to_uppercase();
        if let (Some(channel_size), Some(pubs)) = (ev.channel_size, ev.pubs) {
            lines.push(format!("pub const {upper}_EVENT_CHANNEL_SIZE: usize = {channel_size};"));
            lines.push(format!("pub const {upper}_EVENT_PUB_SIZE: usize = {pubs};"));
        }
        lines.push(format!("pub const {upper}_EVENT_SUB_SIZE: usize = {};", ev.subs));
    }

    // Passkey (feature-gated)
    if env::var("CARGO_FEATURE_PASSKEY_ENTRY").is_ok() {
        if let Some(passkey) = &bc.passkey {
            lines.push(format!("pub const PASSKEY_ENTRY_ENABLED: bool = {};", passkey.enabled));
            lines.push(format!(
                "pub const PASSKEY_ENTRY_TIMEOUT_SECS: u32 = {};",
                passkey.timeout_secs
            ));
        } else {
            // No [ble] section but passkey_entry feature enabled: use defaults
            lines.push("pub const PASSKEY_ENTRY_ENABLED: bool = false;".to_string());
            lines.push(format!(
                "pub const PASSKEY_ENTRY_TIMEOUT_SECS: u32 = {};",
                rmk_config::DEFAULT_PASSKEY_ENTRY_TIMEOUT_SECS
            ));
        }
    }

    lines.join("\n")
}

/// Active Cargo feature flags, lowercased to match `subscriber_default.toml`.
///
/// Cargo exposes each enabled feature as `CARGO_FEATURE_<NAME>` (uppercased,
/// `-` → `_`); we reverse that.
fn collect_active_features() -> Vec<String> {
    env::vars()
        .filter_map(|(key, _)| key.strip_prefix("CARGO_FEATURE_").map(|f| f.to_lowercase()))
        .collect()
}
