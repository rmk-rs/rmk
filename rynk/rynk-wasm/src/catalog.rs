//! The keycode tables, handed to JS whole.
//!
//! A configurator has to offer every keycode the firmware understands, but a
//! TypeScript union is erased at runtime — it cannot be iterated. Without these,
//! a host keeps its own copy of the table and silently stops offering whatever
//! the firmware gains next. The lists come from the same enums the wire uses, so
//! `rmk-types` stays the only place a keycode is declared.

use rynk::rmk_types::keycode::{ConsumerKey, HidKeyCode, SystemControlKey};
use tsify::Ts;
use wasm_bindgen::prelude::*;

use crate::convert_vec;

/// Every HID keycode, in wire order.
#[wasm_bindgen]
pub fn all_hid_keycodes() -> Result<Vec<Ts<HidKeyCode>>, JsError> {
    convert_vec(HidKeyCode::all(), Ts::from_rust)
}

/// The raw byte behind each entry of [`all_hid_keycodes`], in the same order.
///
/// The enum is not contiguous, so a host cannot recover a keycode's HID usage
/// from the list index.
#[wasm_bindgen]
pub fn hid_keycode_values() -> Vec<u8> {
    HidKeyCode::all().map(|k| k as u8).collect()
}

/// Every consumer-page key, in wire order.
#[wasm_bindgen]
pub fn all_consumer_keys() -> Result<Vec<Ts<ConsumerKey>>, JsError> {
    convert_vec(ConsumerKey::all(), Ts::from_rust)
}

/// Every system-control key, in wire order.
#[wasm_bindgen]
pub fn all_system_control_keys() -> Result<Vec<Ts<SystemControlKey>>, JsError> {
    convert_vec(SystemControlKey::all(), Ts::from_rust)
}
