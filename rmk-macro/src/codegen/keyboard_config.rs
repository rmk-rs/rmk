use quote::quote;
use rmk_config::KeyboardTomlConfig;
use rmk_config::resolved::hardware::ChipSeries;
use rmk_config::resolved::{Hardware, Host, Identity, Keymap};
use rmk_types::DEVICE_INFO_STRING_MAX_LEN;

pub(crate) fn read_keyboard_toml_config() -> KeyboardTomlConfig {
    // Get the path of the keyboard config file from the environment variable
    let config_toml_path = std::env::var("KEYBOARD_TOML_PATH")
        .expect("[ERROR]: KEYBOARD_TOML_PATH should be set in `.cargo/config.toml`");

    KeyboardTomlConfig::new_from_toml_path(&config_toml_path)
}

pub(crate) fn expand_keyboard_info(keymap: &Keymap) -> proc_macro2::TokenStream {
    let num_col = keymap.cols as usize;
    let num_row = keymap.rows as usize;
    let num_layer = keymap.layers as usize;
    let total_num_encoder = keymap.num_encoder;
    quote! {
        pub(crate) const COL: usize = #num_col;
        pub(crate) const ROW: usize = #num_row;
        pub(crate) const NUM_LAYER: usize = #num_layer;
        pub(crate) const NUM_ENCODER: usize = #total_num_encoder;
    }
}

pub(crate) fn check_serial(serial: &str, vial: bool, rynk: bool) -> Result<(&str, usize), String> {
    // Match the marker normalization in build_serial_number.
    let id = match serial.strip_prefix("vial:f64c2b3c") {
        Some(rest) => rest.trim_start_matches([':', ';']),
        None => serial.strip_prefix("rynk:").unwrap_or(serial),
    };
    // Windows requires printable ASCII without commas.
    if !id.bytes().all(|b| (0x20..0x7f).contains(&b) && b != b',') {
        return Err(
            "keyboard.toml: `serial_number` must be printable ASCII without commas.".into(),
        );
    }
    let marker_len = if vial {
        "vial:f64c2b3c:".len()
    } else if rynk {
        "rynk:".len()
    } else {
        0
    };
    let serial_len = marker_len + id.len();
    if serial_len > DEVICE_INFO_STRING_MAX_LEN {
        return Err(format!(
            "keyboard.toml: `serial_number` is {serial_len} bytes with its protocol marker, but at most {DEVICE_INFO_STRING_MAX_LEN} fit."
        ));
    }
    Ok((id, DEVICE_INFO_STRING_MAX_LEN - marker_len))
}

pub(crate) fn expand_device_config(
    identity: &Identity,
    hardware: &Hardware,
) -> proc_macro2::TokenStream {
    let pid = identity.product_id;
    let vid = identity.vendor_id;
    let bcd_version = identity.device_version.unwrap_or(0x0010);
    let product_name = identity.product_name.clone();
    let manufacturer = identity.manufacturer.clone();
    let serial_number_tokens = match (&identity.serial_number, &hardware.chip.series) {
        (Some(s), _) => quote! { ::rmk::config::build_serial_number(#s) },
        (None, ChipSeries::Nrf52 | ChipSeries::Esp32) => {
            quote! { ::rmk::config::DeviceConfig::default().serial_number }
        }
        (None, ChipSeries::Rp2040) => {
            quote! { ::rmk::config::rp2040_serial_number(p.FLASH.reborrow()) }
        }
        (None, ChipSeries::Stm32) => {
            quote! { ::rmk::config::build_serial_number(::embassy_stm32::uid::uid()) }
        }
    };

    quote! {
        let keyboard_device_config = ::rmk::config::DeviceConfig {
            vid: #vid,
            pid: #pid,
            bcd_version: #bcd_version,
            manufacturer: #manufacturer,
            product_name: #product_name,
            serial_number: #serial_number_tokens,
        };
    }
}

/// The `[host].unlock_keys` list as a `&'static [(u8, u8)]` literal (empty when unset).
fn unlock_keys_tokens(host: &Host) -> proc_macro2::TokenStream {
    let keys_expr = host.unlock_keys.iter().map(|key| {
        let row = key[0];
        let col = key[1];
        quote! { (#row, #col) }
    });
    quote! { &[#(#keys_expr),*] }
}

pub(crate) fn expand_vial_config(
    host: &Host,
    peripheral_id: Option<usize>,
) -> proc_macro2::TokenStream {
    if !host.vial_enabled {
        return quote! {};
    }
    let unlock_keys = unlock_keys_tokens(host);
    let insecure = host.insecure;
    // Vial uses the UID to warn before restoring a layout to another device.
    let keyboard_id = if let Some(id) = peripheral_id {
        let side = id as u64 + 1;
        quote! {
            &{
                let mut uid = [0; 8];
                uid.copy_from_slice(&VIAL_KEYBOARD_ID);
                (u64::from_be_bytes(uid) ^ #side).to_be_bytes()
            }
        }
    } else {
        quote! { &VIAL_KEYBOARD_ID }
    };
    quote! {
        include!(concat!(env!("OUT_DIR"), "/config_generated.rs"));
        const VIAL_CONFIG: ::rmk::config::VialConfig = ::rmk::config::VialConfig {
            vial_keyboard_id: #keyboard_id,
            vial_keyboard_def: &VIAL_KEYBOARD_DEF,
            unlock_keys: #unlock_keys,
            insecure: #insecure,
        };
    }
}

pub(crate) fn expand_lock_config(host: &Host) -> proc_macro2::TokenStream {
    if !host.rynk_enabled {
        return quote! {};
    }
    let unlock_keys = unlock_keys_tokens(host);
    let insecure = host.insecure;
    let write_requires_unlock = host.write_requires_unlock;
    quote! {
        const LOCK_CONFIG: ::rmk::config::LockConfig = ::rmk::config::LockConfig {
            unlock_keys: #unlock_keys,
            insecure: #insecure,
            write_requires_unlock: #write_requires_unlock,
        };
    }
}
