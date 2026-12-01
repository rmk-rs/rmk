//! Wasm-facing Rynk client handle.
//!
//! JS owns the byte link and hands it to [`connect`], which runs the Rynk
//! handshake and returns a [`RynkClient`] wrapping the session's `Client` and
//! `Driver`. Every method is `&self`, so JS holds a parked
//! [`RynkClient::next_topic`] loop while issuing requests — the same
//! full-duplex contract the native transports get from one session `select`.
//! With no resident task to pump the driver, the in-flight calls elect one:
//! see `RynkClient::drive` for the mechanism.

use core::pin::pin;

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use rynk::rmk_types::action::{EncoderAction, KeyAction};
use rynk::rmk_types::battery::BatteryStatus;
use rynk::rmk_types::combo::Combo;
use rynk::rmk_types::connection::{ConnectionStatus, ConnectionType};
use rynk::rmk_types::fork::Fork;
use rynk::rmk_types::keyboard_macros::{Macro, MacroOp};
use rynk::rmk_types::led_indicator::LedIndicator;
use rynk::rmk_types::morse::Morse;
use rynk::rmk_types::protocol::rynk::{
    BehaviorConfig, DeviceCapabilities, DeviceInfo, GetComboBulkResponse, GetKeymapBulkResponse, GetMorseBulkResponse,
    LockStatus, MatrixState, PeripheralStatus, ProtocolVersion, SetComboBulkRequest, SetKeymapBulkRequest,
    SetMorseBulkRequest, StorageResetMode,
};
use rynk::{Client, Driver, LayoutInfo, RynkDevice, RynkHostError, TopicEvent};
use serde::de::DeserializeOwned;
use tsify::{Ts, Tsify};
use wasm_bindgen::prelude::*;

use crate::transport::{JsByteLink, WasmReader, WasmWriter};
use crate::{to_ts, to_ts_vec};

/// Live Rynk client handle exposed to JavaScript.
///
/// Wraps the session's `Client` + `Driver`. All methods are `&self`: a parked
/// `next_topic()` pull and up to four requests run concurrently (full-duplex),
/// with replies matched back by SEQ. Overlapping a `read_all_*` pager with a
/// bulk write is correct, just slower.
/// Dropping the handle, or closing the JS link, ends the session; the link
/// itself stays open until the page closes it.
#[wasm_bindgen]
pub struct RynkClient {
    client: Client,
    driver: Mutex<CriticalSectionRawMutex, Driver<WasmReader, WasmWriter>>,
}

/// Handshake over an already-open JS link and return a client. The link is the
/// web transport's [`RynkDevice`], so the browser path uses the same connect
/// lifecycle as the native USB/BLE transports.
#[wasm_bindgen]
pub async fn connect(link: JsByteLink) -> Result<RynkClient, JsValue> {
    let (client, driver) = link.connect().await?;
    Ok(RynkClient {
        client,
        driver: Mutex::new(driver),
    })
}

/// Resolve the input route using the same rules as the firmware.
#[wasm_bindgen]
pub fn decide_active_connection(status: Ts<ConnectionStatus>) -> Result<Option<Ts<ConnectionType>>, JsError> {
    Ok(status.to_rust()?.decide_active().map(to_ts).transpose()?)
}

fn from_ts_vec<T: Tsify + DeserializeOwned>(values: &[Ts<T>]) -> Result<Vec<T>, tsify::Error>
where
    T::JsType: Clone,
{
    values.iter().map(Ts::to_rust).collect()
}

impl RynkClient {
    /// Run one client future full-duplex: race it against locking the driver.
    /// The lock winner pumps both directions for every parked call, and
    /// releasing the lock when its own future resolves hands the pump to a
    /// parked call. A dead link surfaces from the pump arm and reproduces for
    /// every later call — the closed transport keeps reporting EOF.
    async fn drive<T>(&self, fut: impl Future<Output = Result<T, RynkHostError>>) -> Result<T, JsValue> {
        let mut fut = pin!(fut);
        match select(self.driver.lock(), &mut fut).await {
            Either::Second(r) => r.map_err(Into::into),
            Either::First(mut driver) => match select(driver.run(&self.client), &mut fut).await {
                Either::First(err) => Err(err.into()),
                Either::Second(r) => r.map_err(Into::into),
            },
        }
    }
}

#[wasm_bindgen]
impl RynkClient {
    /// Pull the next recognized topic push (server→host). Parks until one
    /// arrives; rejects when the link dies. Unrecognized topics are skipped.
    /// JS drives this in a loop, like the native `next_topic()` pull, and it
    /// runs concurrently with the request methods.
    pub async fn next_topic(&self) -> Result<Ts<TopicEvent>, JsValue> {
        let topic = self.drive(async { Ok(self.client.next_topic().await) }).await?;
        Ok(to_ts(topic).map_err(JsError::from)?)
    }

    /// Replace macro `index` with `ops`; the native method takes the ops by reference.
    pub async fn write_macro(&self, index: u8, ops: Vec<Ts<MacroOp>>) -> Result<(), JsValue> {
        let ops = from_ts_vec(&ops).map_err(JsError::from)?;
        self.drive(self.client.write_macro(index, &ops)).await
    }

    /// Bytes `ops` take of the keyboard's macro memory, `macro_space_size`: their
    /// encoding behind its length, a postcard varint the way the firmware keeps a
    /// slot. More than any keyboard holds when they overflow a `Macro`.
    pub fn macro_size(&self, ops: Vec<Ts<MacroOp>>) -> Result<usize, JsError> {
        let ops = from_ts_vec(&ops)?;
        Ok(match Macro::from_slice(&ops) {
            Ok(m) => m.as_bytes().len() + if m.as_bytes().len() < 0x80 { 1 } else { 2 },
            Err(_) => usize::MAX,
        })
    }
}

/// Generate the typed wasm request methods from the native client shape.
/// Convert structured arguments and results at the JS boundary. Tsify retains
/// their TypeScript types, while conversion failures surface as JS errors.
macro_rules! endpoints {
    ($( $name:ident ( $($arg:ident : $arg_ty:ty $(=> $decode:path)?),* )
        -> $rty:ty $(=> $encode:path)? ),* $(,)?) => {
        #[wasm_bindgen]
        impl RynkClient {
            $(
                pub async fn $name(&self, $($arg: $arg_ty),*) -> Result<$rty, JsValue> {
                    $($(let $arg = $decode(&$arg).map_err(JsError::from)?;)?)*
                    let result = self.drive(self.client.$name($($arg),*)).await?;
                    $(let result = $encode(result).map_err(JsError::from)?;)?
                    Ok(result)
                }
            )*
        }
    };
}

endpoints! {
    // system
    get_version() -> Ts<ProtocolVersion> => to_ts,
    get_capabilities() -> Ts<DeviceCapabilities> => to_ts,
    get_device_info() -> Ts<DeviceInfo> => to_ts,
    reboot() -> (),
    bootloader_jump() -> (),
    storage_reset(mode: Ts<StorageResetMode> => Ts::to_rust) -> (),
    // lock gate
    get_lock_status() -> Ts<LockStatus> => to_ts,
    unlock_poll() -> Ts<LockStatus> => to_ts,
    lock() -> (),
    // keymap
    get_key(layer: u8, row: u8, col: u8) -> Ts<KeyAction> => to_ts,
    set_key(layer: u8, row: u8, col: u8, action: Ts<KeyAction> => Ts::to_rust) -> (),
    get_default_layer() -> u8,
    set_default_layer(layer: u8) -> (),
    get_encoder(encoder_id: u8, layer: u8) -> Ts<EncoderAction> => to_ts,
    set_encoder(encoder_id: u8, layer: u8, action: Ts<EncoderAction> => Ts::to_rust) -> (),
    get_keymap_bulk(layer: u8, start_row: u8, start_col: u8) -> Ts<GetKeymapBulkResponse> => to_ts,
    set_keymap_bulk(request: Ts<SetKeymapBulkRequest> => Ts::to_rust) -> (),
    // whole-resource pagers
    read_all_keymap() -> Vec<Ts<KeyAction>> => to_ts_vec,
    write_all_keymap(actions: Vec<Ts<KeyAction>> => from_ts_vec) -> (),
    read_all_combos() -> Vec<Ts<Combo>> => to_ts_vec,
    write_all_combos(configs: Vec<Ts<Combo>> => from_ts_vec) -> (),
    read_all_morses() -> Vec<Ts<Morse>> => to_ts_vec,
    write_all_morses(configs: Vec<Ts<Morse>> => from_ts_vec) -> (),
    get_layout() -> Ts<LayoutInfo> => to_ts,
    // combos / forks / morse / macros
    get_combo(index: u8) -> Ts<Combo> => to_ts,
    set_combo(index: u8, config: Ts<Combo> => Ts::to_rust) -> (),
    get_combo_bulk(start_index: u8) -> Ts<GetComboBulkResponse> => to_ts,
    set_combo_bulk(request: Ts<SetComboBulkRequest> => Ts::to_rust) -> (),
    get_fork(index: u8) -> Ts<Fork> => to_ts,
    set_fork(index: u8, config: Ts<Fork> => Ts::to_rust) -> (),
    get_morse(index: u8) -> Ts<Morse> => to_ts,
    set_morse(index: u8, config: Ts<Morse> => Ts::to_rust) -> (),
    get_morse_bulk(start_index: u8) -> Ts<GetMorseBulkResponse> => to_ts,
    set_morse_bulk(request: Ts<SetMorseBulkRequest> => Ts::to_rust) -> (),
    read_macro(index: u8) -> Vec<Ts<MacroOp>> => to_ts_vec,
    // behavior
    get_behavior() -> Ts<BehaviorConfig> => to_ts,
    set_behavior(config: Ts<BehaviorConfig> => Ts::to_rust) -> (),
    // status
    get_current_layer() -> u8,
    get_matrix_state() -> Ts<MatrixState> => to_ts,
    get_battery_status() -> Ts<BatteryStatus> => to_ts,
    get_led_indicator() -> LedIndicator,
    get_peripheral_status(slot: u8) -> Ts<PeripheralStatus> => to_ts,
    get_wpm() -> u16,
    get_sleep_state() -> bool,
    // connection
    get_connection_type() -> Ts<ConnectionType> => to_ts,
    get_connection_status() -> Ts<ConnectionStatus> => to_ts,
    switch_ble_profile(slot: u8) -> (),
    clear_ble_profile(slot: u8) -> (),
    disconnect_ble_profile(slot: u8) -> (),
}
