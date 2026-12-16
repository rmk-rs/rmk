use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use rmk_config::DebouncerType;
use rmk_config::resolved::hardware::{
    BoardConfig, ChipSeries, KeyInfo, MatrixConfig, MatrixType, UniBodyConfig,
};
use rmk_config::resolved::{Behavior, Hardware, Host, Identity, Keymap, Layout};
use rmk_types::DEVICE_INFO_STRING_MAX_LEN;
use rmk_types::ble::BLE_ADV_NAME_MAX_LEN;

use super::action_parser::{StickyKeyShapes, parse_key_with_shapes};
use super::behavior::expand_behavior_config;
use super::chip::bind_interrupt::expand_bind_interrupt;
use super::chip::chip_init::expand_chip_init;
use super::chip::comm::expand_usb_init;
use super::chip::flash::expand_flash_init;
use super::chip::gpio::expand_output_config;
use super::display::expand_display_config;
use super::entry::expand_rmk_entry;
use super::feature::{get_rmk_features, is_feature_enabled};
use super::import::expand_custom_imports;
use super::input_device::expand_input_device_config;
use super::keyboard_config::{
    expand_device_config, expand_keyboard_info, expand_lock_config, expand_vial_config,
    read_keyboard_toml_config,
};
use super::keymap::expand_default_keymap;
use super::matrix::{expand_bootmagic_check, expand_matrix_config};
use super::registered_processor::expand_registered_processor_init;
use super::split::central::expand_split_central_config;
use super::watchdog::expand_watchdog_init;

/// Parse keyboard mod and generate a valid RMK main function with all needed code
pub(crate) fn parse_keyboard_mod(item_mod: syn::ItemMod) -> TokenStream2 {
    // Reject invalid `#[Overwritten(...)]` attributes up front instead of
    // silently falling back to the generated defaults (#966)
    if let Some(errors) = crate::codegen::override_helper::validate_overwritten_attrs(&item_mod) {
        return errors;
    }

    let rmk_features = get_rmk_features();

    let keyboard_config = read_keyboard_toml_config();

    // Resolve types from keyboard.toml
    let identity = keyboard_config
        .identity()
        .expect("failed to resolve identity config");
    let host = keyboard_config.host();
    let hardware = keyboard_config
        .hardware()
        .expect("failed to resolve hardware config");
    let behavior = keyboard_config
        .behavior()
        .expect("failed to resolve behavior config");
    let keymap = keyboard_config
        .keymap()
        .expect("failed to resolve keymap config");
    let layout = keyboard_config
        .layout()
        .expect("failed to resolve layout config");

    validate_feature_config_parity(
        &rmk_features,
        hardware.storage.is_some(),
        host.vial_enabled,
        host.rynk_enabled,
        hardware
            .dfu
            .as_ref()
            .is_some_and(|dfu| !dfu.unlock_keys.is_empty()),
    )
    .unwrap_or_else(|err| panic!("{err}"));

    // Reject oversized strings before firmware initialization.
    let name_len = identity.product_name.len();
    let profiles = rmk_types::constants::NUM_BLE_PROFILES;
    let suffix_len = if rmk_types::constants::BLE_PROFILE_NAME_SUFFIX && profiles > 0 {
        format!("_{profiles}").len()
    } else {
        0
    };
    let vendor_len = identity.manufacturer.len();
    // Match the marker normalization in build_serial_number.
    let serial_id = identity.serial_number.as_deref().map_or("", |serial| {
        match serial.strip_prefix("vial:f64c2b3c") {
            Some(rest) => rest.trim_start_matches([':', ';']),
            None => serial.strip_prefix("rynk:").unwrap_or(serial),
        }
    });
    // Windows requires printable ASCII without commas.
    if !serial_id
        .bytes()
        .all(|b| (0x20..0x7f).contains(&b) && b != b',')
    {
        return quote! { compile_error!("keyboard.toml: `serial_number` must be printable ASCII without commas."); };
    }
    let marker_len = if host.vial_enabled {
        "vial:f64c2b3c:".len()
    } else if host.rynk_enabled || is_feature_enabled(&rmk_features, "dongle") {
        "rynk:".len()
    } else {
        0
    };
    let serial_len = marker_len + serial_id.len();
    if serial_len > DEVICE_INFO_STRING_MAX_LEN {
        let msg = format!(
            "keyboard.toml: `serial_number` is {serial_len} bytes with its protocol marker, but at most {DEVICE_INFO_STRING_MAX_LEN} fit."
        );
        return quote! { compile_error!(#msg); };
    }
    for (field, len, max) in [
        ("product_name", name_len, BLE_ADV_NAME_MAX_LEN - suffix_len),
        ("manufacturer", vendor_len, DEVICE_INFO_STRING_MAX_LEN),
    ] {
        if hardware.communication.ble_enabled() && len > max {
            let msg =
                format!("keyboard.toml: `{field}` is {len} bytes, but BLE fits at most {max}.");
            return quote! { compile_error!(#msg); };
        }
    }

    let has_custom_entry = item_mod.content.as_ref().is_some_and(|(_, items)| {
        items.iter().any(|item| {
            let syn::Item::Fn(item_fn) = item else {
                return false;
            };
            matches!(
                crate::codegen::override_helper::find_overwritten(item_fn),
                Some(Ok(crate::codegen::override_helper::Overwritten::Entry))
            )
        })
    });
    let sticky_key_shapes =
        infer_sticky_key_shapes(&keymap, &behavior, &rmk_features, has_custom_entry);

    // Generate imports and statics
    let imports_and_statics = expand_imports_and_constants(&host, &hardware, &behavior, &keymap);

    // Generate main function body
    let main_function = expand_main(
        &identity,
        &host,
        &hardware,
        &behavior,
        &keymap,
        &layout,
        item_mod,
        &rmk_features,
        sticky_key_shapes,
    );

    quote! {
        #imports_and_statics

        #main_function
    }
}

/// Determine which Sticky effect handlers a generated, immutable keyboard can
/// reach. Manual entry points and mutable keymaps keep every handler.
fn infer_sticky_key_shapes(
    keymap: &Keymap,
    behavior: &Behavior,
    rmk_features: &Option<Vec<String>>,
    has_custom_entry: bool,
) -> StickyKeyShapes {
    if has_custom_entry
        || rmk_features.is_none()
        || ["vial", "rynk", "storage"]
            .iter()
            .any(|feature| is_feature_enabled(rmk_features, feature))
    {
        return StickyKeyShapes::ALL;
    }

    let profiles = behavior
        .morse
        .as_ref()
        .map(|morse| morse.profiles.clone())
        .filter(|profiles| !profiles.is_empty());
    let sticky_profiles = behavior
        .sticky_key
        .as_ref()
        .map(|sticky| sticky.profiles.clone())
        .filter(|profiles| !profiles.is_empty());
    let mut shapes = StickyKeyShapes::default();
    let mut include = |action: &str| {
        shapes.include(
            parse_key_with_shapes(action.to_string(), &profiles, &sticky_profiles).sticky_shapes,
        );
    };

    for action in keymap.keymap.iter().flatten().flatten() {
        include(action);
    }
    for [clockwise, counter_clockwise] in keymap.encoder_map.iter().flatten() {
        include(clockwise);
        include(counter_clockwise);
    }
    if let Some(combos) = &behavior.combos {
        for combo in &combos.combos {
            for trigger in &combo.actions {
                include(trigger);
            }
            include(&combo.output);
        }
    }
    if let Some(forks) = &behavior.forks {
        for fork in &forks.forks {
            include(&fork.trigger);
            if let Some(negative_output) = &fork.negative_output {
                include(negative_output);
            }
            include(&fork.positive_output);
        }
    }

    // Morse and macro slots hold plain Actions, and keyboard.toml rejects Sticky
    // syntax there, so they add no shapes.
    shapes
}

fn validate_feature_config_parity(
    rmk_features: &Option<Vec<String>>,
    storage_in_config: bool,
    vial_in_config: bool,
    rynk_in_config: bool,
    dfu_unlock_keys_in_config: bool,
) -> Result<(), String> {
    // A feature enabled in keyboard.toml must have its rmk Cargo feature enabled, and vice versa.
    // (Cargo feature, keyboard.toml field, enabled in keyboard.toml?)
    for (feature, config_field, in_config) in [
        ("storage", "storage.enabled", storage_in_config),
        ("vial", "host.vial_enabled", vial_in_config),
        ("rynk", "host.rynk_enabled", rynk_in_config),
    ] {
        if in_config == is_feature_enabled(rmk_features, feature) {
            continue;
        }
        return Err(if in_config {
            format!(
                "If the \"{feature}\" Cargo feature is disabled, `{config_field}` must be set to false in keyboard.toml."
            )
        } else {
            format!(
                "`{config_field} = false` in keyboard.toml requires disabling the \"{feature}\" Cargo feature for rmk in Cargo.toml (for example with `default-features = false` and explicitly re-enabling the features you need)."
            )
        });
    }

    if vial_in_config && rynk_in_config {
        return Err(
            "`host.vial_enabled` and `host.rynk_enabled` are mutually exclusive — set exactly one to true (the underlying Cargo features for rmk also conflict).".to_string(),
        );
    }

    if dfu_unlock_keys_in_config != is_feature_enabled(rmk_features, "dfu_lock") {
        return Err(if dfu_unlock_keys_in_config {
            "`[dfu].unlock_keys` requires enabling rmk's \"dfu_lock\" Cargo feature.".to_string()
        } else {
            "The \"dfu_lock\" Cargo feature requires a non-empty `[dfu].unlock_keys` list."
                .to_string()
        });
    }

    Ok(())
}

pub(crate) fn expand_imports_and_constants(
    host: &Host,
    hardware: &Hardware,
    behavior: &Behavior,
    keymap: &Keymap,
) -> TokenStream2 {
    // Generate keyboard info and number of rows/cols/layers
    let keyboard_info_static_var = expand_keyboard_info(keymap);
    // Generate default keymap
    let default_keymap = expand_default_keymap(keymap, behavior);
    // Generate vial config
    let vial_static_var = expand_vial_config(host);
    // Generate rynk lock-gate config
    let lock_static_var = expand_lock_config(host);

    // Generate extra imports, panic handler and logger
    let imports = match hardware.chip.series {
        ChipSeries::Esp32 => quote! {
            use esp_alloc as _;
            use esp_backtrace as _;
            ::esp_bootloader_esp_idf::esp_app_desc!();
        },
        _ => {
            // If defmt_log is disabled, add an empty defmt logger impl
            if hardware.dependency.defmt_log {
                quote! {
                    use panic_probe as _;
                    use defmt_rtt as _;
                }
            } else {
                quote! {
                    use panic_probe as _;

                    #[::defmt::global_logger]
                    struct Logger;

                    unsafe impl ::defmt::Logger for Logger {
                        fn acquire() {}
                        unsafe fn flush() {}
                        unsafe fn release() {}
                        unsafe fn write(_bytes: &[u8]) {}
                    }
                }
            }
        }
    };

    quote! {
        #imports

        #keyboard_info_static_var
        #vial_static_var
        #lock_static_var
        #default_keymap
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_main(
    identity: &Identity,
    host: &Host,
    hardware: &Hardware,
    behavior: &Behavior,
    keymap: &Keymap,
    layout: &Layout,
    item_mod: syn::ItemMod,
    rmk_features: &Option<Vec<String>>,
    sticky_key_shapes: StickyKeyShapes,
) -> TokenStream2 {
    // Expand components of main function
    let imports = expand_custom_imports(&item_mod);
    let display_config = match &hardware.board {
        BoardConfig::UniBody(_) => hardware.display.as_ref(),
        BoardConfig::Split(split_config) => split_config.central.display.as_ref(),
    };
    let (display_init, display_interrupt, display_task) =
        expand_display_config(&hardware.chip.series, display_config);
    let bind_interrupt = expand_bind_interrupt(
        hardware,
        &item_mod,
        hardware.dfu.as_ref(),
        &display_interrupt,
    );
    let chip_init = expand_chip_init(hardware, None, &item_mod);
    let device_config = expand_device_config(identity, hardware);
    let usb_init = expand_usb_init(hardware, &item_mod);
    let flash_init = expand_flash_init(hardware, hardware.dfu.as_ref());
    let behavior_config = expand_behavior_config(behavior);
    let matrix_config = expand_matrix_config(hardware, rmk_features);
    let output_config = expand_output_config(hardware);
    let keymap_and_storage = expand_keymap_and_storage(hardware, keymap);
    let split_central_config = expand_split_central_config(hardware);
    let (input_device_config, devices, processors) = expand_input_device_config(hardware);
    let matrix_and_keyboard = expand_matrix_and_keyboard_init(hardware, sticky_key_shapes);
    let (registered_processor_initializers, mut registered_processors) =
        expand_registered_processor_init(hardware, &item_mod);

    // Declare dfu_lock (if enabled) so it can be pushed as a Runnable task.
    // Check the feature at macro-expansion time so we never emit `#[cfg]`
    // into the user's crate (avoids "unexpected cfg condition" warnings).
    let dfu_lock_enabled = is_feature_enabled(rmk_features, "dfu_lock");
    let dfu_lock_init = if let Some(ref dfu) = hardware.dfu {
        if dfu_lock_enabled && !dfu.unlock_keys.is_empty() {
            registered_processors.push(quote! { dfu_lock.run() });
            quote! {
                let mut dfu_lock = ::rmk::dfu::DfuLock::new(&DFU_UNLOCK_KEYS, &keymap);
            }
        } else {
            quote! {}
        }
    } else {
        quote! {}
    };

    // Register peripheral firmware binaries for automatic dfu_split updates
    let split_firmware_init = if is_feature_enabled(rmk_features, "dfu_split") {
        expand_split_firmware_init(&hardware.board)
    } else {
        quote! {}
    };

    registered_processors.extend(display_task);

    let (layout_blob_static, rynk_config_fields) = if host.rynk_enabled {
        let blob_lit = proc_macro2::Literal::byte_string(&layout.blob);
        (
            quote! { static LAYOUT_BLOB: &[u8] = #blob_lit; },
            quote! {
                lock_config: LOCK_CONFIG,
                layout_blob: LAYOUT_BLOB,
            },
        )
    } else {
        (quote! {}, quote! {})
    };

    let host_service_init = if host.rynk_enabled || host.vial_enabled {
        quote! {
            let host_service = ::rmk::host::HostService::new(&keymap, &rmk_config);
        }
    } else {
        quote! {}
    };

    let (watchdog_init, watchdog_task) = expand_watchdog_init(hardware);

    let run_rmk = expand_rmk_entry(
        hardware,
        host,
        behavior,
        &item_mod,
        devices,
        processors,
        registered_processors,
        watchdog_task,
    );

    let vial_config = host
        .vial_enabled
        .then(|| quote! { vial_config: VIAL_CONFIG, });
    let storage_config = hardware
        .storage
        .is_some()
        .then(|| quote! { storage_config, });

    let main_function_sig = if hardware.chip.series == ChipSeries::Esp32 {
        quote! {
            #[::esp_rtos::main]
            async fn main(_s: ::embassy_executor::Spawner)
        }
    } else {
        quote! {
            #[::embassy_executor::main]
            async fn main(spawner: ::embassy_executor::Spawner)
        }
    };

    quote! {
        #imports

        #bind_interrupt

        #main_function_sig {
            // Initialize peripherals as `p`
            #chip_init

            #device_config

            // Initialize usb driver as `driver`
            #usb_init

            // Initialize behavior config config as `behavior_config`
            #behavior_config

            // Initialize matrix config as `(row_pins, col_pins)` or `direct_pins`
            #matrix_config

            // Initialize static output pins
            #output_config

            // Initialize flash driver as `storage_partition` and storage config as `storage_config`
            #flash_init

            // Bake the physical-layout blob (rynk) as a compile-time const
            #layout_blob_static

            #[allow(clippy::needless_update)]
            let rmk_config = ::rmk::config::RmkConfig {
                device_config: keyboard_device_config,
                #vial_config
                #rynk_config_fields
                #storage_config
                ..Default::default()
            };

            // Initialize the registered processors
            #registered_processor_initializers

            // Initialize the storage and keymap, as `storage` and `keymap`
            #keymap_and_storage

            // Initialize the matrix + keyboard, as `matrix` and `keyboard`
            #matrix_and_keyboard

            // Initialize the host (Vial / Rynk) service, as `host_service`
            #host_service_init

            // Initialize input device config as `input_device_config` and processor as `processor`
            #input_device_config

            // Initialize display (if configured)
            #display_init

            // Initialize split central config(if needed)
            #split_central_config

            // Initialize watchdog
            #watchdog_init

            // Initialize dfu lock
            #dfu_lock_init

            // Register peripheral firmware binaries for split dfu updates
            #split_firmware_init

            // Start
            #run_rmk
        }
    }
}

/// Generate `set_firmware_update_data` calls for each peripheral that has a
/// `firmware` path configured in `keyboard.toml`.
fn expand_split_firmware_init(board: &BoardConfig) -> TokenStream2 {
    let BoardConfig::Split(split_config) = board else {
        return quote! {};
    };

    let inits: Vec<_> = split_config
        .peripheral
        .iter()
        .enumerate()
        .filter_map(|(id, p)| {
            p.firmware.as_ref().map(|path| {
                quote! {
                    {
                        const FW: &[u8] =
                            ::core::include_bytes!(::core::concat!(
                                ::core::env!("CARGO_MANIFEST_DIR"), "/", #path
                            ));
                        let _ = ::rmk::dfu::set_firmware_update_data(
                            #id, FW, ::rmk::crc32::crc32(FW)
                        );
                    }
                }
            })
        })
        .collect();

    if inits.is_empty() {
        quote! {}
    } else {
        quote! {
            #(#inits)*
        }
    }
}

// TODO: move this function to a separate folder
pub(crate) fn expand_keymap_and_storage(hardware: &Hardware, keymap: &Keymap) -> TokenStream2 {
    let row = keymap.rows as usize;
    let col = keymap.cols as usize;

    let initialize_positional_config = if keymap.key_info.is_empty()
        || keymap.key_info.iter().all(|row| {
            row.iter().all(|key| {
                key.hand != 'L'
                    && key.hand != 'l'
                    && key.hand != 'R'
                    && key.hand != 'r'
                    && key.hand != '*'
            })
        })
        || keymap.key_info.len() != row
        || keymap.key_info[0].len() != col
    {
        quote! { let per_key_config = ::rmk::config::PositionalConfig::default(); }
    } else {
        let key_info_config = expand_key_info(&keymap.key_info);
        quote! { let per_key_config = ::rmk::config::PositionalConfig::new(#key_info_config); }
    };

    let total_num_encoders = keymap.num_encoder;

    let keymap_data_init = if total_num_encoders == 0 {
        quote! {
            let mut keymap_data = ::rmk::KeymapData::new(get_default_keymap());
        }
    } else {
        quote! {
            let mut keymap_data = ::rmk::KeymapData::new_with_encoder(
                get_default_keymap(),
                get_default_encoder_map(),
            );
        }
    };

    if hardware.storage.is_some() {
        quote! {
            #initialize_positional_config
            #keymap_data_init
            let (keymap, mut storage) = ::rmk::initialize_keymap_and_storage(
                &mut keymap_data,
                storage_partition,
                &rmk_config.storage_config,
                &mut behavior_config,
                &per_key_config,
            ).await;
        }
    } else {
        quote! {
            #initialize_positional_config
            #keymap_data_init
            let keymap = ::rmk::initialize_keymap(
                &mut keymap_data,
                &mut behavior_config,
                &per_key_config,
            ).await;
        }
    }
}

pub(crate) fn expand_matrix_and_keyboard_init(
    hardware: &Hardware,
    sticky_key_shapes: StickyKeyShapes,
) -> TokenStream2 {
    let matrix = match &hardware.board {
        BoardConfig::UniBody(UniBodyConfig {
            matrix: matrix_config,
            input_device: _,
        }) => {
            let bootmagic = expand_bootmagic_check(matrix_config);
            let debouncer_type = get_debouncer_type(matrix_config);
            match matrix_config.matrix_type {
                MatrixType::Normal => {
                    let col2row = !matrix_config.row2col;
                    quote! {
                        #bootmagic
                        let debouncer = #debouncer_type::new();
                        let mut matrix = ::rmk::matrix::Matrix::<_, _, _, ROW, COL, #col2row>::new(row_pins, col_pins, debouncer);
                    }
                }
                MatrixType::DirectPin => {
                    let low_active = matrix_config.direct_pin_low_active;
                    quote! {
                        #bootmagic
                        let debouncer = #debouncer_type::new();
                        let mut matrix = ::rmk::matrix::direct_pin::DirectPinMatrix::<_, _, ROW, COL, SIZE>::new(direct_pins, debouncer, #low_active);
                    }
                }
            }
        }
        BoardConfig::Split(split_config) => {
            // Matrix config for split central
            let central_row = split_config.central.rows;
            let central_row_offset = split_config.central.row_offset;
            let central_col = split_config.central.cols;
            let central_col_offset = split_config.central.col_offset;
            let col2row = !split_config.central.matrix.row2col;
            let bootmagic = expand_bootmagic_check(&split_config.central.matrix);
            let debouncer_type = get_debouncer_type(&split_config.central.matrix);
            match split_config.central.matrix.matrix_type {
                MatrixType::Normal => {
                    quote! {
                        #bootmagic
                        let debouncer = #debouncer_type::new();
                        let mut matrix = ::rmk::matrix::Matrix::<_, _, _, #central_row, #central_col, #col2row, #central_row_offset, #central_col_offset>::new(row_pins, col_pins, debouncer);
                    }
                }
                MatrixType::DirectPin => {
                    let low_active = split_config.central.matrix.direct_pin_low_active;
                    let size = split_config.central.rows * split_config.central.cols;
                    quote! {
                        #bootmagic
                        let debouncer = #debouncer_type::new();
                        let mut matrix = ::rmk::matrix::direct_pin::DirectPinMatrix::<_, _, #central_row, #central_col, #size, #central_row_offset, #central_col_offset>::new(direct_pins, debouncer, #low_active);
                    }
                }
            }
        }
    };
    let keyboard = expand_keyboard_init(sticky_key_shapes);
    quote! {
        #keyboard
        #matrix
    }
}

fn expand_keyboard_init(sticky_key_shapes: StickyKeyShapes) -> TokenStream2 {
    let modifier = sticky_key_shapes.modifier;
    let layer = sticky_key_shapes.layer;
    let tap_key = sticky_key_shapes.tap_key;
    quote! {
        const RMK_HAS_STICKY_MODIFIER: bool = #modifier;
        const RMK_HAS_STICKY_LAYER: bool = #layer;
        const RMK_HAS_STICKY_TAP_KEY: bool = #tap_key;
        let mut keyboard = ::rmk::keyboard::Keyboard::<
            RMK_HAS_STICKY_MODIFIER,
            RMK_HAS_STICKY_LAYER,
            RMK_HAS_STICKY_TAP_KEY,
        >::new_with_sticky_shapes(&keymap);
    }
}

/// Push rows in the key_info
fn expand_key_info(info: &Vec<Vec<KeyInfo>>) -> proc_macro2::TokenStream {
    let mut rows = vec![];
    for row in info {
        rows.push(expand_key_info_row(row));
    }
    quote! { [#(#rows), *] }
}

/// Push keys info in the row
fn expand_key_info_row(row: &Vec<KeyInfo>) -> proc_macro2::TokenStream {
    let mut key_info = vec![];
    for key in row {
        let hand = match key.hand {
            'l' | 'L' => quote! { rmk::types::key_position::Hand::Left },
            'r' | 'R' => quote! { rmk::types::key_position::Hand::Right },
            '*' => quote! { rmk::types::key_position::Hand::Bilateral },
            _ => quote! { rmk::types::key_position::Hand::Unknown },
        };
        key_info.push(hand);
    }
    quote! { [#(#key_info), *] }
}

/// Get debouncer type
pub(crate) fn get_debouncer_type(matrix_config: &MatrixConfig) -> TokenStream2 {
    match matrix_config.debouncer {
        DebouncerType::Fast => quote! { ::rmk::debounce::fast_debouncer::FastDebouncer },
        DebouncerType::Default => quote! { ::rmk::debounce::default_debouncer::DefaultDebouncer },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rmk_config::resolved::behavior::{
        Combo, Combos, Fork, Forks, Morse, MorseKey, MorseProfile,
    };

    use super::{
        Behavior, Keymap, StickyKeyShapes, expand_keyboard_init, infer_sticky_key_shapes,
        validate_feature_config_parity,
    };

    /// Build the enabled-Cargo-features list that `validate_feature_config_parity` reads.
    fn features(enabled: &[&str]) -> Option<Vec<String>> {
        Some(enabled.iter().map(|f| f.to_string()).collect())
    }

    fn keymap(matrix_action: &str, encoder_actions: Option<[&str; 2]>) -> Keymap {
        Keymap {
            rows: 1,
            cols: 1,
            layers: 1,
            keymap: vec![vec![vec![matrix_action.to_string()]]],
            encoder_map: encoder_actions
                .map(|[clockwise, counter_clockwise]| {
                    vec![vec![[clockwise.to_string(), counter_clockwise.to_string()]]]
                })
                .unwrap_or_default(),
            key_info: vec![vec![Default::default()]],
            num_encoder: usize::from(encoder_actions.is_some()),
        }
    }

    fn behavior(combos: Vec<Combo>, forks: Vec<Fork>) -> Behavior {
        Behavior {
            tri_layer: None,
            one_shot_timeout_ms: None,
            one_shot_modifiers: Default::default(),
            mouse_key: Default::default(),
            combos: (!combos.is_empty()).then_some(Combos {
                combos,
                timeout_ms: None,
                prior_idle_time_ms: None,
            }),
            macros: None,
            forks: (!forks.is_empty()).then_some(Forks { forks }),
            morse: None,
            sticky_key: None,
            auto_mouse_layer: Vec::new(),
        }
    }

    fn infer(keymap: &Keymap, behavior: &Behavior) -> StickyKeyShapes {
        infer_sticky_key_shapes(keymap, behavior, &features(&[]), false)
    }

    fn modifier_shape() -> StickyKeyShapes {
        StickyKeyShapes {
            modifier: true,
            ..Default::default()
        }
    }

    fn layer_shape() -> StickyKeyShapes {
        StickyKeyShapes {
            layer: true,
            ..Default::default()
        }
    }

    fn tap_key_shape() -> StickyKeyShapes {
        StickyKeyShapes {
            tap_key: true,
            ..Default::default()
        }
    }

    #[test]
    fn matrix_and_encoder_endpoints_each_contribute() {
        let mut matrix = keymap("A", None);
        matrix.keymap = vec![vec![vec!["A".to_string(), "OSM(LShift)".to_string()]]];
        assert_eq!(infer(&matrix, &behavior(vec![], vec![])), modifier_shape());

        assert_eq!(
            infer(
                &keymap("A", Some(["OSL(1)", "A"])),
                &behavior(vec![], vec![]),
            ),
            layer_shape()
        );
        assert_eq!(
            infer(
                &keymap("A", Some(["A", "SK(Tab, [])"])),
                &behavior(vec![], vec![]),
            ),
            tap_key_shape()
        );
    }

    #[test]
    fn combo_input_and_output_each_contribute() {
        let input = Combo {
            actions: vec!["A".to_string(), "OSM(LShift)".to_string()],
            output: "A".to_string(),
            layer: None,
        };
        assert_eq!(
            infer(&keymap("A", None), &behavior(vec![input], vec![])),
            modifier_shape()
        );

        let output = Combo {
            actions: vec!["A".to_string()],
            output: "OSL(1)".to_string(),
            layer: None,
        };
        assert_eq!(
            infer(&keymap("A", None), &behavior(vec![output], vec![])),
            layer_shape()
        );
    }

    fn fork(trigger: &str, negative_output: &str, positive_output: &str) -> Fork {
        Fork {
            trigger: trigger.to_string(),
            negative_output: Some(negative_output.to_string()),
            positive_output: positive_output.to_string(),
            match_any: Some("Shift".to_string()),
            match_none: None,
            kept_modifiers: None,
            bindable: false,
            layers: u32::MAX,
        }
    }

    #[test]
    fn fork_endpoints_each_contribute() {
        for (fork, expected) in [
            (fork("OSM(LShift)", "A", "A"), modifier_shape()),
            (fork("A", "OSL(1)", "A"), layer_shape()),
            (fork("A", "A", "SK(Tab, [])"), tap_key_shape()),
        ] {
            assert_eq!(
                infer(&keymap("A", None), &behavior(vec![], vec![fork])),
                expected
            );
        }
    }

    #[test]
    fn empty_static_keymap_needs_no_sticky_handler() {
        let mut empty = keymap("A", None);
        empty.rows = 0;
        empty.cols = 0;
        empty.layers = 0;
        empty.keymap.clear();
        empty.key_info.clear();

        assert_eq!(
            infer(&empty, &behavior(vec![], vec![])),
            StickyKeyShapes::default()
        );
    }

    #[test]
    fn generated_keyboard_init_preserves_every_shape_tuple() {
        for modifier in [false, true] {
            for layer in [false, true] {
                for tap_key in [false, true] {
                    let tokens = expand_keyboard_init(StickyKeyShapes {
                        modifier,
                        layer,
                        tap_key,
                    })
                    .to_string()
                    .chars()
                    .filter(|ch| !ch.is_whitespace())
                    .collect::<String>();

                    assert!(
                        tokens.contains(&format!("constRMK_HAS_STICKY_MODIFIER:bool={modifier};"))
                    );
                    assert!(tokens.contains(&format!("constRMK_HAS_STICKY_LAYER:bool={layer};")));
                    assert!(
                        tokens.contains(&format!("constRMK_HAS_STICKY_TAP_KEY:bool={tap_key};"))
                    );
                    assert!(tokens.contains(
                        "Keyboard::<RMK_HAS_STICKY_MODIFIER,RMK_HAS_STICKY_LAYER,RMK_HAS_STICKY_TAP_KEY,>::new_with_sticky_shapes"
                    ));
                }
            }
        }
    }

    #[test]
    fn runtime_mutable_uncertain_and_custom_entries_force_all_shapes() {
        let keymap = keymap("OSL(1)", None);
        let behavior = behavior(vec![], vec![]);

        for enabled in ["vial", "rynk", "storage"] {
            assert_eq!(
                infer_sticky_key_shapes(&keymap, &behavior, &features(&[enabled]), false),
                StickyKeyShapes::ALL,
                "{enabled}"
            );
        }
        assert_eq!(
            infer_sticky_key_shapes(&keymap, &behavior, &None, false),
            StickyKeyShapes::ALL
        );
        assert_eq!(
            infer_sticky_key_shapes(&keymap, &behavior, &features(&[]), true),
            StickyKeyShapes::ALL
        );
    }

    #[test]
    fn morse_action_only_outputs_do_not_enable_sticky_dispatch() {
        use rmk_types::action::{Action, KeyAction};
        use rmk_types::modifier::ModifierCombination;

        let mut behavior = behavior(vec![], vec![]);
        behavior.morse = Some(Morse {
            enable_flow_tap: false,
            prior_idle_time_ms: 120,
            default_profile: MorseProfile {
                enable_flow_tap: None,
                unilateral_tap: None,
                permissive_hold: false,
                hold_on_other_press: false,
                normal_mode: false,
                hold_timeout_ms: None,
                gap_timeout_ms: None,
                quick_tap_timeout_ms: None,
            },
            profiles: HashMap::new(),
            morses: vec![MorseKey {
                profile: None,
                tap: Some("OSM(LShift)".to_string()),
                hold: None,
                hold_after_tap: None,
                double_tap: None,
                tap_actions: None,
                hold_actions: None,
                morse_actions: None,
            }],
        });

        assert_eq!(
            infer(&keymap("A", None), &behavior),
            StickyKeyShapes::default()
        );
        assert_eq!(
            KeyAction::Sticky(Action::Modifier(ModifierCombination::LSHIFT), 0).to_action(),
            Action::No
        );
    }

    #[test]
    fn accepts_matching_feature_config_states() {
        assert!(
            validate_feature_config_parity(
                &features(&["storage", "vial"]),
                true,
                true,
                false,
                false,
            )
            .is_ok()
        );
        assert!(validate_feature_config_parity(&features(&[]), false, false, false, false).is_ok());
        assert!(
            validate_feature_config_parity(&features(&["storage"]), true, false, false, false)
                .is_ok()
        );
        assert!(
            validate_feature_config_parity(
                &features(&["storage", "rynk"]),
                true,
                false,
                true,
                false,
            )
            .is_ok()
        );
        assert!(
            validate_feature_config_parity(&features(&["dfu_lock"]), false, false, false, true,)
                .is_ok()
        );
    }

    #[test]
    fn rejects_storage_enabled_in_config_without_feature() {
        let err =
            validate_feature_config_parity(&features(&[]), true, false, false, false).unwrap_err();
        assert_eq!(
            err,
            "If the \"storage\" Cargo feature is disabled, `storage.enabled` must be set to false in keyboard.toml."
        );
    }

    #[test]
    fn rejects_storage_feature_without_config() {
        let err =
            validate_feature_config_parity(&features(&["storage"]), false, false, false, false)
                .unwrap_err();
        assert_eq!(
            err,
            "`storage.enabled = false` in keyboard.toml requires disabling the \"storage\" Cargo feature for rmk in Cargo.toml (for example with `default-features = false` and explicitly re-enabling the features you need)."
        );
    }

    #[test]
    fn rejects_vial_enabled_in_config_without_feature() {
        let err =
            validate_feature_config_parity(&features(&[]), false, true, false, false).unwrap_err();
        assert_eq!(
            err,
            "If the \"vial\" Cargo feature is disabled, `host.vial_enabled` must be set to false in keyboard.toml."
        );
    }

    #[test]
    fn rejects_vial_feature_without_config() {
        let err = validate_feature_config_parity(&features(&["vial"]), false, false, false, false)
            .unwrap_err();
        assert_eq!(
            err,
            "`host.vial_enabled = false` in keyboard.toml requires disabling the \"vial\" Cargo feature for rmk in Cargo.toml (for example with `default-features = false` and explicitly re-enabling the features you need)."
        );
    }

    #[test]
    fn rejects_rynk_enabled_in_config_without_feature() {
        let err =
            validate_feature_config_parity(&features(&[]), false, false, true, false).unwrap_err();
        assert_eq!(
            err,
            "If the \"rynk\" Cargo feature is disabled, `host.rynk_enabled` must be set to false in keyboard.toml."
        );
    }

    #[test]
    fn rejects_rynk_feature_without_config() {
        let err = validate_feature_config_parity(&features(&["rynk"]), false, false, false, false)
            .unwrap_err();
        assert_eq!(
            err,
            "`host.rynk_enabled = false` in keyboard.toml requires disabling the \"rynk\" Cargo feature for rmk in Cargo.toml (for example with `default-features = false` and explicitly re-enabling the features you need)."
        );
    }

    #[test]
    fn rejects_vial_and_rynk_both_enabled() {
        let err =
            validate_feature_config_parity(&features(&["vial", "rynk"]), false, true, true, false)
                .unwrap_err();
        assert_eq!(
            err,
            "`host.vial_enabled` and `host.rynk_enabled` are mutually exclusive — set exactly one to true (the underlying Cargo features for rmk also conflict)."
        );
    }

    #[test]
    fn rejects_dfu_unlock_keys_without_feature() {
        let err =
            validate_feature_config_parity(&features(&[]), false, false, false, true).unwrap_err();
        assert_eq!(
            err,
            "`[dfu].unlock_keys` requires enabling rmk's \"dfu_lock\" Cargo feature."
        );
    }

    #[test]
    fn rejects_dfu_lock_feature_without_unlock_keys() {
        let err =
            validate_feature_config_parity(&features(&["dfu_lock"]), false, false, false, false)
                .unwrap_err();
        assert_eq!(
            err,
            "The \"dfu_lock\" Cargo feature requires a non-empty `[dfu].unlock_keys` list."
        );
    }
}
