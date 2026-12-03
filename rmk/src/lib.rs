#![doc = include_str!("../README.md")]
//! ## Feature flags
#![doc = document_features::document_features!()]
// Add docs.rs logo
#![doc(
    html_logo_url = "https://github.com/rmk-rs/rmk/blob/dad1f922f471127f5449262c4cb4a922e351bf43/docs/images/rmk_logo.svg?raw=true"
)]
// Make compiler and rust analyzer happy
#![allow(dead_code)]
#![allow(non_snake_case, non_upper_case_globals)]
#![allow(async_fn_in_trait)]
// Lints below fire inside `#[gatt_service]`/`#[gatt_server]` attribute-macro
// expansions from trouble-host; we can't annotate the generated code, so
// suppress them crate-wide rather than littering individual BLE structs.
#![allow(clippy::needless_borrows_for_generic_args)]
#![allow(clippy::needless_update)]
// Enable std for espidf and test. The `std` feature is test-only, and
// `test_support` needs std in the build the integration tests link against —
// that one is not `cfg(test)`, since `tests/` is a separate target.
#![cfg_attr(not(any(test, feature = "std")), no_std)]

// Mutual exclusivity guard
#[cfg(all(feature = "rynk", feature = "vial"))]
compile_error!("features `rynk` and `vial` are mutually exclusive");

// `host` needs a concrete configurator protocol to expose `HostService`.
#[cfg(all(feature = "host", not(any(feature = "rynk", feature = "vial"))))]
compile_error!("feature `host` requires enabling either `rynk` or `vial`");

#[cfg(all(feature = "dongle", not(feature = "_ble")))]
compile_error!("feature `dongle` requires a BLE chip feature (e.g. `nrf52840_ble`)");

#[cfg(all(feature = "usb_log", feature = "_usb_high_speed"))]
compile_error!(
    "`usb_log` is not supported on high-speed USB chips yet: embassy-usb-logger \
     only handles 64-byte packets, which high-speed bulk endpoints can't use. \
     Use `defmt` logging on these chips."
);

#[cfg(all(feature = "dfu_split", feature = "_ble"))]
compile_error!(
    "`dfu_split` is not supported on BLE keyboards yet: the DFU passthrough only \
     runs over the wired split transport. Disable `dfu_split` on BLE builds."
);

// Firmware DFU builds require a chip backend. Host tests use the generic
// updater through the test-only `std` feature.
#[cfg(all(
    feature = "_dfu",
    not(feature = "std"),
    not(any(feature = "dfu_rp", feature = "dfu_nrf"))
))]
compile_error!("feature `_dfu` requires `dfu_rp` or `dfu_nrf`");
#[cfg(all(feature = "dfu_split", not(feature = "_dfu")))]
compile_error!("feature `dfu_split` requires the `_dfu` feature — enable `dfu_rp` or `dfu_nrf`");
#[cfg(all(feature = "dfu_ext", not(feature = "_dfu")))]
compile_error!("feature `dfu_ext` requires the `_dfu` feature — enable `dfu_rp` or `dfu_nrf`");
#[cfg(all(feature = "dfu_lock", not(feature = "_dfu")))]
compile_error!("feature `dfu_lock` requires the `_dfu` feature — enable `dfu_rp` or `dfu_nrf`");

// Re-export self as ::rmk for macro-generated code to work both inside and outside the crate
extern crate self as rmk;

// TODO: re-export to `constants`?
pub(crate) use rmk_types::constants::*;

// This mod MUST go first, so that the others see its macros.
pub(crate) mod fmt;

#[cfg(feature = "defmt")]
#[doc(hidden)]
pub use defmt as __defmt;
pub use embassy_futures;
#[cfg(not(any(cortex_m)))]
pub use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as RawMutex;
#[cfg(cortex_m)]
pub use embassy_sync::blocking_mutex::raw::ThreadModeRawMutex as RawMutex;
pub use embassy_time;
pub use futures;
pub use heapless;
// Re-exported here so generated code from `#[rmk_keyboard]` and pure-Rust API
// users can spawn the auto mouse layer task without depending on internal
// module paths.
pub use keyboard::auto_mouse_layer::AutoMouseLayerRunner;
use keymap::KeyMap;
pub use keymap::KeymapData;
#[cfg(feature = "log")]
#[doc(hidden)]
pub use log as __log;
pub use rmk_macro as macros;
// Spells a macro's text as `MacroOp::Char`s: `text!("hi")`.
pub use rmk_macro::text;
pub use rmk_types as types;
#[cfg(feature = "_ble")]
pub use trouble_host::prelude::*;
#[cfg(feature = "storage")]
use {embedded_storage_async::nor_flash::NorFlash as AsyncNorFlash, storage::Storage};

use crate::config::PositionalConfig;

// ============================================================================
// The Base — Pure Contracts, Bus & Runtime Services
// ============================================================================
pub mod boot;
pub mod channel;
pub mod config;
pub mod core_traits;
pub mod event;
pub mod hid;
pub mod state;
#[cfg(feature = "storage")]
pub mod storage;

// ============================================================================
// The Core — Hardware- & Transport-Free Keyboard Engine
// ============================================================================
pub mod keyboard;
pub mod keymap;
#[cfg(any(feature = "host_lock", feature = "split_peripheral_bootloader"))]
mod matrix_state;
pub mod sleep;

// ============================================================================
// Plug-in Adapters — Hardware I/O, Transports & Protocols
// ============================================================================
pub mod debounce;
#[cfg(feature = "display")]
pub mod display;
pub mod driver;
pub mod input_device;
pub mod matrix;
pub mod processor;
#[cfg(feature = "watchdog")]
pub mod watchdog;

#[cfg(feature = "_ble")]
pub mod ble;
#[cfg(feature = "_ble")]
pub(crate) mod ble_stack;
#[cfg(not(feature = "_no_usb"))]
pub mod usb;

#[cfg(any(test, feature = "dfu_split"))]
pub mod crc32;
#[cfg(feature = "custom_message")]
pub mod custom_message;
#[cfg(feature = "_dfu")]
pub mod dfu;
#[cfg(feature = "dongle")]
pub mod dongle;
#[cfg(feature = "host")]
pub mod host;
#[cfg(feature = "split")]
pub mod split;

pub mod helper_macro;
pub mod layout_macro;

// Test-only helpers for `#[cfg(test)]` modules under `src/` and for the
// simulator harness in `tests/integration/simulator`; never part of a firmware
// build.
#[cfg(any(test, feature = "std"))]
#[doc(hidden)]
pub mod test_support;

/// Await `future` through a poll that is never inlined, so its temporaries live in their
/// own stack frame instead of the caller's, which stays on the stack under every later poll.
pub(crate) fn poll_separately<F: core::future::Future>(
    mut future: core::pin::Pin<&mut F>,
) -> impl core::future::Future<Output = F::Output> {
    #[inline(never)]
    fn poll<F: core::future::Future>(
        future: core::pin::Pin<&mut F>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<F::Output> {
        future.poll(cx)
    }

    core::future::poll_fn(move |cx| poll(future.as_mut(), cx))
}

pub async fn initialize_keymap<
    'a,
    const ROW: usize,
    const COL: usize,
    const NUM_LAYER: usize,
    const NUM_ENCODER: usize,
    const NUM_TOUCHPAD: usize,
>(
    data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
    behavior_config: &'a mut config::BehaviorConfig,
    positional_config: &'a PositionalConfig<ROW, COL>,
) -> KeyMap<'a> {
    KeyMap::new(data, behavior_config, positional_config).await
}

#[cfg(feature = "storage")]
pub async fn initialize_keymap_and_storage<
    'a,
    F: AsyncNorFlash,
    const ROW: usize,
    const COL: usize,
    const NUM_LAYER: usize,
    const NUM_ENCODER: usize,
    const NUM_TOUCHPAD: usize,
>(
    data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
    flash: F,
    storage_config: &config::StorageConfig,
    behavior_config: &'a mut config::BehaviorConfig,
    positional_config: &'a PositionalConfig<ROW, COL>,
) -> (KeyMap<'a>, Storage<F>) {
    // `mut` is only taken by the host build's keymap restore below.
    #[cfg_attr(not(feature = "host"), allow(unused_mut))]
    let mut storage = Storage::new(flash, storage_config).await;

    #[cfg(feature = "host")]
    let keymap = KeyMap::new_from_storage(data, Some(&mut storage), behavior_config, positional_config).await;
    #[cfg(not(feature = "host"))]
    let keymap = KeyMap::new(data, behavior_config, positional_config).await;

    (keymap, storage)
}
