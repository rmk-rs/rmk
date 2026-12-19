//! Exposed channels which can be used to share data across devices & processors

#[cfg(feature = "_ble")]
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::channel::Channel;
#[cfg(feature = "_ble")]
use embassy_sync::signal::Signal;
pub use embassy_sync::{blocking_mutex, channel, pubsub, zerocopy_channel};
use rmk_types::connection::ConnectionType;
#[cfg(feature = "_ble")]
use rmk_types::led_indicator::LedIndicator;
use usbd_hid::descriptor::{MediaKeyboardReport, SystemControlReport};

#[cfg(feature = "steno")]
use crate::hid::StenoReport;
use crate::hid::{KeyboardReport, MouseReport, Report};
use crate::{REPORT_CHANNEL_SIZE, RawMutex};

pub(crate) type ReportChannel = Channel<RawMutex, Report, REPORT_CHANNEL_SIZE>;

/// Signal for LED indicator, used in BLE keyboards only since BLE receiving is not async
#[cfg(feature = "_ble")]
pub(crate) static LED_SIGNAL: Signal<RawMutex, LedIndicator> = Signal::new();

/// Drained by the USB HID writer task. Routed through `crate::state::send_hid_report`
/// from the keyboard task and ad-hoc producers (e.g. steno chord output).
#[cfg(not(feature = "_no_usb"))]
pub static USB_REPORT_CHANNEL: ReportChannel = Channel::new();

/// Drained by the BLE HID writer task. Routed through `crate::state::send_hid_report`.
#[cfg(feature = "_ble")]
pub static BLE_REPORT_CHANNEL: ReportChannel = Channel::new();

pub(crate) fn report_channel(transport: ConnectionType) -> Option<&'static ReportChannel> {
    match transport {
        #[cfg(not(feature = "_no_usb"))]
        ConnectionType::Usb => Some(&USB_REPORT_CHANNEL),
        #[cfg(feature = "_ble")]
        ConnectionType::Ble => Some(&BLE_REPORT_CHANNEL),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Drains queued reports for `transport` and leaves an all-up report of every
/// type for its writer. Called on active-transport flips so the previous host
/// releases any pressed keys and buttons without replaying stale queued reports later.
pub(crate) fn clear_and_release_report_channel(transport: ConnectionType) {
    if let Some(ch) = report_channel(transport) {
        ch.clear();
        for report in [
            Report::KeyboardReport(KeyboardReport::default()),
            Report::MouseReport(MouseReport::default()),
            Report::MediaKeyboardReport(MediaKeyboardReport { usage_id: 0 }),
            Report::SystemControlReport(SystemControlReport { usage_id: 0 }),
            #[cfg(feature = "steno")]
            Report::StenoReport(StenoReport::default()),
        ] {
            let _ = ch.try_send(report);
        }
    }
}

/// The dongle's dedicated profile, numbered after the host profiles so pairing a
/// dongle never touches a host bond. Selected only via the `SwitchToDongle` key,
/// never by profile cycling.
#[cfg(all(feature = "_ble", feature = "dongle"))]
pub(crate) const DONGLE_PROFILE: u8 = crate::NUM_BLE_PROFILES as u8;

/// A profile command from the keyboard or host.
#[cfg(feature = "_ble")]
#[derive(Debug)]
pub(crate) enum BleProfileAction {
    Switch(u8),
    /// Disconnect a profile. The selected profile then waits for a new host and keeps its bond until one pairs.
    Disconnect(u8),
    Previous,
    Next,
    /// Clear a profile's bond without selecting it. None means clearing the current profile.
    ClearBond(Option<u8>),
}

#[cfg(feature = "_ble")]
pub(crate) static BLE_PROFILE_CHANNEL: Channel<RawMutex, BleProfileAction, 1> = Channel::new();

/// Global flag indicating BLE passkey entry mode is active.
/// Set when `PassKeyInput` event arrives, cleared on submit/cancel/timeout.
#[cfg(feature = "_ble")]
pub static PASSKEY_ENTRY_MODE: AtomicBool = AtomicBool::new(false);

/// Signal carrying the passkey result from the keyboard task back to the GATT task.
/// `Some(passkey)` = submit, `None` = cancel.
#[cfg(feature = "_ble")]
pub static PASSKEY_RESPONSE: Signal<RawMutex, Option<u32>> = Signal::new();

/// Start a new passkey entry session.
///
/// Resets the response signal before enabling passkey mode so an immediate
/// keyboard response cannot be dropped by a late reset.
#[cfg(feature = "_ble")]
pub fn begin_passkey_entry_session() {
    PASSKEY_RESPONSE.reset();
    PASSKEY_ENTRY_MODE.store(true, Ordering::Release);
}

/// End the current passkey entry session.
#[cfg(feature = "_ble")]
pub fn end_passkey_entry_session() {
    PASSKEY_ENTRY_MODE.store(false, Ordering::Release);
}

/// Drop guard that clears passkey mode whenever the surrounding task exits.
#[cfg(feature = "_ble")]
pub struct PasskeyCleanupGuard;

#[cfg(feature = "_ble")]
impl Default for PasskeyCleanupGuard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "_ble")]
impl PasskeyCleanupGuard {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "_ble")]
impl Drop for PasskeyCleanupGuard {
    fn drop(&mut self) {
        end_passkey_entry_session();
    }
}
