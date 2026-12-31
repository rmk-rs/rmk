//! Wasm-facing Rynk client handle.
//!
//! JS owns the byte link and hands it to [`connect`], which runs the Rynk
//! handshake and returns a [`RynkClient`] wrapping the session's `Client` and
//! `Driver`. Every method is `&self`, so JS holds a parked
//! [`RynkClient::next_topic`] loop while issuing requests — the same
//! full-duplex contract the native transports get from one session `select`.
//! With no resident task to pump the driver, the in-flight calls elect one:
//! see `RynkClient::drive` for the mechanism.

use embassy_futures::select::{Either, select};
use futures_intrusive::sync::LocalMutex;
use rynk::rmk_types::action::{EncoderAction, KeyAction};
use rynk::rmk_types::auto_mouse_layer::AutoMouseLayer;
use rynk::rmk_types::battery::BatteryStatus;
use rynk::rmk_types::combo::Combo;
use rynk::rmk_types::connection::{ConnectionStatus, ConnectionType};
use rynk::rmk_types::fork::Fork;
use rynk::rmk_types::key_group::KeyGroup;
use rynk::rmk_types::keyboard_macros::{Macro, MacroOp};
use rynk::rmk_types::led_indicator::LedIndicator;
use rynk::rmk_types::morse::Morse;
use rynk::rmk_types::protocol::rynk::{
    BehaviorConfig, DeviceCapabilities, DeviceInfo, GetComboBulkResponse, GetKeymapBulkResponse, GetMorseBulkResponse,
    LockStatus, MatrixState, PeripheralStatus, ProtocolVersion, SetComboBulkRequest, SetKeymapBulkRequest,
    SetMorseBulkRequest, StorageResetMode,
};
use rynk::rmk_types::sleep::SleepState;
use rynk::rmk_types::sticky::StickyProfile;
use rynk::{Client, Driver, LayoutInfo, RynkDevice, RynkHostError, TopicEvent};
use tsify::Ts;
use wasm_bindgen::prelude::*;

use crate::convert_vec;
use crate::transport::{JsByteLink, WasmReader, WasmWriter};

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
    // A single-waker lock lets JS promises wake one another forever, starving I/O.
    driver: LocalMutex<Driver<WasmReader, WasmWriter>>,
}

/// Handshake over an already-open JS link and return a client. The link is the
/// web transport's [`RynkDevice`], so the browser path uses the same connect
/// lifecycle as the native USB/BLE transports.
#[wasm_bindgen]
pub async fn connect(link: JsByteLink) -> Result<RynkClient, JsValue> {
    let (client, driver) = link.connect().await?;
    Ok(RynkClient {
        client,
        driver: LocalMutex::new(driver, true),
    })
}

/// Resolve the input route using the same rules as the firmware.
#[wasm_bindgen]
pub fn decide_active_connection(status: Ts<ConnectionStatus>) -> Result<Option<Ts<ConnectionType>>, JsError> {
    let active = status.to_rust()?.decide_active();
    Ok(active.as_ref().map(Ts::from_rust).transpose()?)
}

impl RynkClient {
    /// One caller pumps the link for everyone. Its lock passes to the next
    /// waiter as soon as the call completes or the link fails.
    async fn drive<T>(&self, fut: impl Future<Output = Result<T, RynkHostError>>) -> Result<T, JsValue> {
        let pump = async { self.driver.lock().await.run(&self.client).await };
        match select(pump, fut).await {
            Either::First(err) => Err(err.into()),
            Either::Second(result) => result.map_err(Into::into),
        }
    }
}

#[wasm_bindgen]
impl RynkClient {
    /// Independent requests JS can issue alongside a parked topic read.
    #[wasm_bindgen(getter)]
    pub fn max_in_flight(&self) -> usize {
        rynk::MAX_IN_FLIGHT
    }

    /// Pull the next recognized topic push (server→host). Parks until one
    /// arrives; rejects when the link dies. Unrecognized topics are skipped.
    /// JS drives this in a loop, like the native `next_topic()` pull, and it
    /// runs concurrently with the request methods.
    pub async fn next_topic(&self) -> Result<Ts<TopicEvent>, JsValue> {
        let topic = self.drive(async { Ok(self.client.next_topic().await) }).await?;
        Ok(Ts::from_rust(&topic).map_err(JsError::from)?)
    }

    /// Replace macro `index` with `ops`; the native method takes the ops by reference.
    pub async fn write_macro(&self, index: u8, ops: Vec<Ts<MacroOp>>) -> Result<(), JsValue> {
        let ops = convert_vec(ops, Ts::to_rust)?;
        self.drive(self.client.write_macro(index, &ops)).await
    }

    /// Bytes `ops` take of the keyboard's macro memory, `macro_space_size`: their
    /// encoding behind its length, a postcard varint the way the firmware keeps a
    /// slot. More than any keyboard holds when they overflow a `Macro`.
    pub fn macro_size(&self, ops: Vec<Ts<MacroOp>>) -> Result<usize, JsError> {
        let ops = convert_vec(ops, Ts::to_rust)?;
        Ok(match Macro::from_slice(&ops) {
            Ok(m) => m.as_bytes().len() + if m.as_bytes().len() < 0x80 { 1 } else { 2 },
            Err(_) => usize::MAX,
        })
    }

    /// Whether replacing key group `current` with `next` fits this keyboard's key group limits
    /// (`max_key_group_items` and `key_group_pool_size`) when `used` entries are occupied.
    pub fn key_group_fits(&self, used: u16, current: Ts<KeyGroup>, next: Ts<KeyGroup>) -> Result<bool, JsError> {
        Ok(self.client.key_group_fits(used, &current.to_rust()?, &next.to_rust()?))
    }
}

/// Convert `Ts<T>` and `Vec<Ts<T>>` when forwarding WASM calls to the native client.
macro_rules! endpoints {
    (@convert Ts, $value:ident, $convert:path) => { $convert(&$value).map_err(JsError::from)? };
    (@convert Vec, $value:ident, $convert:path) => { convert_vec($value, $convert)? };
    (@convert $plain:tt, $value:ident, $convert:path) => { $value };
    ($( $name:ident ( $($arg:ident : $arg_ty:ident $(<$arg_inner:ty>)?),* )
        -> $ret:tt $(<$ret_inner:ty>)? ),* $(,)?) => {
        #[wasm_bindgen]
        impl RynkClient {
            $(
                pub async fn $name(&self, $($arg: $arg_ty $(<$arg_inner>)?),*) -> Result<$ret $(<$ret_inner>)?, JsValue> {
                    let result = self.drive(self.client.$name(
                        $(endpoints!(@convert $arg_ty, $arg, Ts::to_rust)),*
                    )).await?;
                    Ok(endpoints!(@convert $ret, result, Ts::from_rust))
                }
            )*
        }
    };
}

endpoints! {
    // system
    get_version() -> Ts<ProtocolVersion>,
    get_capabilities() -> Ts<DeviceCapabilities>,
    get_device_info() -> Ts<DeviceInfo>,
    reboot() -> (),
    bootloader_jump() -> (),
    storage_reset(mode: Ts<StorageResetMode>) -> (),
    // lock gate
    get_lock_status() -> Ts<LockStatus>,
    unlock_poll() -> Ts<LockStatus>,
    lock() -> (),
    // keymap
    get_key(layer: u8, row: u8, col: u8) -> Ts<KeyAction>,
    set_key(layer: u8, row: u8, col: u8, action: Ts<KeyAction>) -> (),
    get_default_layer() -> u8,
    set_default_layer(layer: u8) -> (),
    get_encoder(encoder_id: u8, layer: u8) -> Ts<EncoderAction>,
    set_encoder(encoder_id: u8, layer: u8, action: Ts<EncoderAction>) -> (),
    get_keymap_bulk(layer: u8, start_row: u8, start_col: u8) -> Ts<GetKeymapBulkResponse>,
    set_keymap_bulk(request: Ts<SetKeymapBulkRequest>) -> (),
    // whole-resource pagers
    read_all_keymap() -> Vec<Ts<KeyAction>>,
    write_all_keymap(actions: Vec<Ts<KeyAction>>) -> (),
    read_all_combos() -> Vec<Ts<Combo>>,
    write_all_combos(configs: Vec<Ts<Combo>>) -> (),
    read_all_morses() -> Vec<Ts<Morse>>,
    write_all_morses(configs: Vec<Ts<Morse>>) -> (),
    get_layout() -> Ts<LayoutInfo>,
    // combos / forks / morse / macros
    get_combo(index: u8) -> Ts<Combo>,
    set_combo(index: u8, config: Ts<Combo>) -> (),
    get_combo_bulk(start_index: u8) -> Ts<GetComboBulkResponse>,
    set_combo_bulk(request: Ts<SetComboBulkRequest>) -> (),
    get_fork(index: u8) -> Ts<Fork>,
    set_fork(index: u8, config: Ts<Fork>) -> (),
    get_morse(index: u8) -> Ts<Morse>,
    set_morse(index: u8, config: Ts<Morse>) -> (),
    get_morse_bulk(start_index: u8) -> Ts<GetMorseBulkResponse>,
    set_morse_bulk(request: Ts<SetMorseBulkRequest>) -> (),
    read_macro(index: u8) -> Vec<Ts<MacroOp>>,
    // behavior
    get_behavior() -> Ts<BehaviorConfig>,
    set_behavior(config: Ts<BehaviorConfig>) -> (),
    get_sticky_profile(index: u8) -> Ts<StickyProfile>,
    set_sticky_profile(index: u8, config: Ts<StickyProfile>) -> (),
    get_key_group_pool_usage() -> u16,
    get_auto_mouse_layer(index: u8) -> Ts<AutoMouseLayer>,
    set_auto_mouse_layer(index: u8, config: Ts<AutoMouseLayer>) -> (),
    // status
    get_current_layer() -> u8,
    get_matrix_state() -> Ts<MatrixState>,
    get_battery_status() -> Ts<BatteryStatus>,
    get_led_indicator() -> LedIndicator,
    get_peripheral_status(slot: u8) -> Ts<PeripheralStatus>,
    get_wpm() -> u16,
    get_sleep_state() -> Ts<SleepState>,
    // connection
    get_connection_type() -> Ts<ConnectionType>,
    get_connection_status() -> Ts<ConnectionStatus>,
    switch_ble_profile(slot: u8) -> (),
    clear_ble_profile(slot: u8) -> (),
    disconnect_ble_profile(slot: u8) -> (),
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Wake, Waker};

    use js_sys::{Promise, Uint8Array};
    use rynk::rmk_types::protocol::rynk::{Cmd, RynkError, RynkHeader, encode_frame};
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;

    #[wasm_bindgen]
    struct HandshakeLink;

    #[wasm_bindgen]
    impl HandshakeLink {
        pub fn send(&self, _bytes: Uint8Array) -> Promise {
            Promise::resolve(&JsValue::UNDEFINED)
        }

        pub fn recv(&self) -> Promise {
            let mut buf = [0; 256];
            let header = |cmd, seq| RynkHeader { cmd, seq };
            let version = Ok::<_, RynkError>(ProtocolVersion::CURRENT);
            let caps = Ok::<_, RynkError>(DeviceCapabilities::default());
            let n = encode_frame(&mut buf, header(Cmd::GetVersion, 1), &version).unwrap();
            let m = encode_frame(&mut buf[n..], header(Cmd::GetCapabilities, 2), &caps).unwrap();
            Promise::resolve(&JsValue::from(Uint8Array::from(&buf[..n + m])))
        }
    }

    #[wasm_bindgen_test]
    async fn requests_wait_for_io_without_waking_each_other_behind_a_topic_reader() {
        #[derive(Default)]
        struct Waiter(AtomicBool);
        impl Wake for Waiter {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let client = connect(JsValue::from(HandshakeLink).unchecked_into()).await.unwrap();
        let mut topic = core::pin::pin!(client.next_topic());
        assert!(embassy_futures::poll_once(topic.as_mut()).is_pending());
        // Two extra callers compete for the first free slot.
        let mut requests: Vec<_> = (0..client.max_in_flight() + 2)
            .map(|_| (Box::pin(client.get_version()), Arc::<Waiter>::default()))
            .collect();
        for (request, waiter) in &mut requests {
            let waker = Waker::from(waiter.clone());
            assert!(request.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
        }
        assert!(requests.iter().all(|(_, w)| !w.0.load(Ordering::Relaxed)));
    }
}
