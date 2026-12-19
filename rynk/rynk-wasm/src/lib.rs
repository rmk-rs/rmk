//! Wasm package for the Rynk host client.
//!
//! JS owns the WebSerial/WebHID link, probes the protocol version, then hands the
//! open byte link to [`client::connect`]. Native targets compile an empty crate.
//! Build with `wasm-pack build --target web`.
#![cfg(target_arch = "wasm32")]

mod catalog;
mod client;
mod transport;

use wasm_bindgen::prelude::*;

fn convert_vec<T, U>(
    values: impl IntoIterator<Item = T>,
    convert: impl Fn(&T) -> Result<U, tsify::Error>,
) -> Result<Vec<U>, JsError> {
    values
        .into_iter()
        .map(|value| convert(&value).map_err(JsError::from))
        .collect()
}

#[wasm_bindgen(start)]
pub fn init() {
    console_error_panic_hook::set_once();
    let _ = console_log::init_with_level(log::Level::Debug);
}
