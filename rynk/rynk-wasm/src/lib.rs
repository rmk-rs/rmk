//! Wasm package for the Rynk host client.
//!
//! JS owns the WebSerial/WebHID link, probes the protocol version, then hands the
//! open byte link to [`client::connect`]. Native targets compile an empty crate.
//! Build with `wasm-pack build --target web`.
#![cfg(target_arch = "wasm32")]

mod catalog;
mod client;
mod transport;

use serde::Serialize;
use tsify::{Ts, Tsify};
use wasm_bindgen::prelude::*;

fn to_ts<T: Tsify + Serialize>(value: T) -> Result<Ts<T>, tsify::Error> {
    value.into_ts()
}

fn to_ts_vec<T: Tsify + Serialize>(values: impl IntoIterator<Item = T>) -> Result<Vec<Ts<T>>, tsify::Error> {
    values.into_iter().map(to_ts).collect()
}

#[wasm_bindgen(start)]
pub fn init() {
    console_error_panic_hook::set_once();
    let _ = console_log::init_with_level(log::Level::Debug);
}
