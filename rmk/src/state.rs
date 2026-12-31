use core::cell::RefCell;
use core::future::{Future, poll_fn};
use core::pin::pin;
#[cfg(any(feature = "_ble", not(feature = "_no_usb")))]
use core::sync::atomic::AtomicU8;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;

use embassy_sync::blocking_mutex::Mutex;
#[cfg(feature = "split")]
use embassy_sync::waitqueue::WakerRegistration;
#[cfg(feature = "_ble")]
use embassy_sync::watch::Watch;
#[cfg(feature = "split")]
use rmk_types::battery::BatteryStatus;
#[cfg(feature = "_ble")]
use rmk_types::ble::{BleState, BleStatus};
use rmk_types::connection::{ConnectionStatus, ConnectionType, UsbState};
#[cfg(any(feature = "_ble", not(feature = "_no_usb")))]
use rmk_types::led_indicator::LedIndicator;
#[cfg(all(feature = "split", feature = "rynk"))]
use rmk_types::protocol::rynk::PeripheralStatus;
use usbd_hid::descriptor::{MediaKeyboardReport, SystemControlReport};

use crate::RawMutex;
#[cfg(any(feature = "_ble", not(feature = "_no_usb")))]
use crate::event::LedIndicatorEvent;
#[cfg(feature = "split")]
use crate::event::{BatteryStatusEvent, PeripheralBatteryEvent, PeripheralConnectedEvent};
use crate::event::{ConnectionStatusChangeEvent, publish_event};
use crate::hid::Report;

/// Timestamp of the last key action, the value is the number of seconds since the boot.
#[cfg(feature = "_ble")]
pub(crate) static LAST_KEY_TIMESTAMP: Watch<RawMutex, u32, { crate::NUM_HOST_LINKS }> = Watch::new();

/// Single source of truth for transport state and routing. All writes go
/// through the mutator helpers below so the active-output cascade runs and
/// change events fire on every transition.
static CONNECTION_STATUS: Mutex<RawMutex, RefCell<ConnectionStatus>> =
    Mutex::new(RefCell::new(ConnectionStatus::new()));

pub(crate) fn active_transport() -> Option<ConnectionType> {
    CONNECTION_STATUS.lock(|c| c.borrow().decide_active())
}

/// Whether a host uses the keyboard's reports now or may connect any moment.
/// An input for the sleep manager only: other code reads the resulting state
/// from [`SleepStateEvent`](crate::event::SleepStateEvent).
pub(crate) fn host_listening() -> bool {
    CONNECTION_STATUS.lock(|c| {
        let c = c.borrow();
        #[cfg(feature = "_ble")]
        {
            let profile = c.selected_profile();
            // Advertising counts even while a suspended USB host is the active one.
            if profile.state == BleState::Advertising {
                return true;
            }
            if c.decide_active() == Some(ConnectionType::Ble) {
                return !profile.suspended;
            }
        }
        c.usb == UsbState::Configured
    })
}

/// Snapshot of the current connection status.
///
/// Nothing is retained on [`ConnectionStatusChangeEvent`]: subscribe before reading
/// this, or a transition landing in between is lost.
pub fn current_connection_status() -> ConnectionStatus {
    CONNECTION_STATUS.lock(|c| c.borrow().clone())
}

pub(crate) fn current_usb_state() -> UsbState {
    current_connection_status().usb
}

/// The selected BLE profile's status, with the same subscribe-first rule as [`current_connection_status`].
#[cfg(feature = "_ble")]
pub fn current_ble_status() -> BleStatus {
    current_connection_status().selected_profile()
}

/// Waits until `f` holds for the connection status, then returns that status.
#[cfg(feature = "_ble")]
pub(crate) async fn wait_for_connection_status(f: impl Fn(&ConnectionStatus) -> bool) -> ConnectionStatus {
    use crate::event::{EventSubscriber, SubscribableEvent};

    // Subscribe first, so a change made after the check below still wakes us.
    let mut changes = ConnectionStatusChangeEvent::subscriber();
    loop {
        let status = current_connection_status();
        if f(&status) {
            return status;
        }
        changes.next_event().await;
    }
}

/// Sync a connection status snapshot from the central on a split peripheral,
/// without running the local host active-output cascade.
#[cfg(feature = "split")]
pub(crate) fn sync_connection_status(status: ConnectionStatus) {
    let changed = CONNECTION_STATUS.lock(|c| {
        let mut c = c.borrow_mut();
        if *c == status {
            return false;
        }
        *c = status.clone();
        true
    });
    if changed {
        publish_event(ConnectionStatusChangeEvent(status));
    }
}

/// Read-modify-write the local connection status and run the active-output cascade.
pub(crate) fn update_connection_status(f: &mut dyn FnMut(&mut ConnectionStatus)) {
    let Some((prev_active, prev_selected, new)) = CONNECTION_STATUS.lock(|c| {
        let mut c = c.borrow_mut();
        let prev = c.clone();
        f(&mut c);
        (prev != *c).then(|| (prev.decide_active(), prev.selected, c.clone()))
    }) else {
        return;
    };
    #[cfg(all(not(feature = "_ble"), feature = "_no_usb"))]
    let _ = prev_selected;

    let new_active = new.decide_active();
    if prev_active != new_active
        && let Some(prev_active) = prev_active
    {
        // Drain after the commit so any producer racing past the mutex reads
        // the new state and routes to the new channel rather than the one
        // about to be cleared.
        crate::channel::clear_and_release_report_channel(prev_active);
    }

    #[cfg(not(feature = "_no_usb"))]
    if matches!(new.usb, UsbState::Disabled | UsbState::Enabled) {
        USB_LEDS.store(0, Ordering::Relaxed);
    }
    #[cfg(feature = "_ble")]
    for (ble, leds) in new.ble.iter().zip(&BLE_LEDS) {
        if ble.state != BleState::Connected {
            leds.store(0, Ordering::Relaxed);
        }
    }
    #[cfg(any(feature = "_ble", not(feature = "_no_usb")))]
    if prev_active != new_active || (new_active == Some(ConnectionType::Ble) && prev_selected != new.selected) {
        let bits = match new_active {
            #[cfg(not(feature = "_no_usb"))]
            Some(ConnectionType::Usb) => USB_LEDS.load(Ordering::Relaxed),
            #[cfg(feature = "_ble")]
            Some(ConnectionType::Ble) => BLE_LEDS
                .get(new.selected as usize)
                .map_or(0, |leds| leds.load(Ordering::Relaxed)),
            _ => 0,
        };
        publish_event(LedIndicatorEvent::new(LedIndicator::from_bits(bits)));
    }

    publish_event(ConnectionStatusChangeEvent(new));
    crate::sleep::host_changed();
}

pub fn set_usb_state(s: UsbState) {
    update_connection_status(&mut |c| c.usb = s);
}

#[cfg(feature = "_ble")]
pub(crate) fn set_ble_state(profile: u8, state: BleState) {
    update_connection_status(&mut |c| {
        let profile = &mut c.ble[profile as usize];
        profile.state = state;
        // A host that connects or encrypts the link again is awake.
        profile.suspended = false;
    });
}

/// Record HID suspend (`true`) or resume (`false`) from the host on `profile`.
/// A suspend is ignored unless the profile is `Connected`.
#[cfg(feature = "_ble")]
pub(crate) fn set_ble_host_suspended(profile: u8, suspended: bool) {
    update_connection_status(&mut |c| {
        let profile = &mut c.ble[profile as usize];
        profile.suspended = suspended && profile.state == BleState::Connected;
    });
}

pub(crate) fn set_ble_bonded(profile: u8, bonded: bool) {
    update_connection_status(&mut |c| c.ble[profile as usize].bonded = bonded);
}

pub(crate) fn select_ble_profile(profile: u8) {
    update_connection_status(&mut |c| c.selected = profile);
}

/// Persistence is the caller's responsibility: `storage::store` the new
/// `ConnectionType`.
pub(crate) fn set_preferred_connection(t: ConnectionType) {
    update_connection_status(&mut |c| c.preferred = t);
}

/// Flip preferred transport (USB <-> BLE) and return the new preference.
/// Persistence is the caller's responsibility.
#[cfg(all(feature = "_ble", not(feature = "_no_usb")))]
pub(crate) fn toggle_preferred_connection() -> ConnectionType {
    let mut new = ConnectionType::Usb;
    update_connection_status(&mut |c| {
        c.preferred = match c.preferred {
            ConnectionType::Usb => ConnectionType::Ble,
            ConnectionType::Ble => ConnectionType::Usb,
        };
        new = c.preferred;
    });
    new
}

/// The selected BLE profile.
#[cfg(feature = "_ble")]
pub(crate) fn current_profile() -> u8 {
    CONNECTION_STATUS.lock(|c| c.borrow().selected)
}

fn active_report_channel() -> Option<(ConnectionType, &'static crate::channel::ReportChannel)> {
    let transport = active_transport()?;
    crate::channel::report_channel(transport).map(|ch| (transport, ch))
}

static HID_REPORTS_MUTED: AtomicBool = AtomicBool::new(false);

/// Keep input from reaching the host, for user code that takes the input
/// itself, such as a macro recorder.
///
/// While muted, every HID report is sent empty, with no keys or buttons
/// pressed and no motion. This includes pointing devices. Empty reports are
/// sent rather than none so that whatever was held gets released on the host.
/// Events are not affected.
pub fn set_hid_reports_muted(muted: bool) {
    HID_REPORTS_MUTED.store(muted, Ordering::Relaxed);
}

/// `report`, or an empty report of the same kind while reports are muted.
fn maybe_mute(report: Report) -> Report {
    if !HID_REPORTS_MUTED.load(Ordering::Relaxed) {
        return report;
    }
    match report {
        Report::KeyboardReport(_) => Report::KeyboardReport(Default::default()),
        Report::MouseReport(_) => Report::MouseReport(Default::default()),
        Report::MediaKeyboardReport(_) => Report::MediaKeyboardReport(MediaKeyboardReport { usage_id: 0 }),
        Report::SystemControlReport(_) => Report::SystemControlReport(SystemControlReport { usage_id: 0 }),
        #[cfg(feature = "steno")]
        Report::StenoReport(_) => Report::StenoReport(Default::default()),
    }
}

/// Reports generated while no transport is selected are dropped on the floor.
pub(crate) async fn send_hid_report(report: Report) {
    let Some((transport, ch)) = active_report_channel() else {
        return;
    };
    // A BLE profile switch keeps the transport, but the report must not reach the new host.
    #[cfg(feature = "_ble")]
    let profile = current_profile();

    let mut send = pin!(ch.send(maybe_mute(report)));
    poll_fn(|cx| {
        if active_transport() != Some(transport) {
            return Poll::Ready(());
        }
        #[cfg(feature = "_ble")]
        if current_profile() != profile {
            return Poll::Ready(());
        }
        send.as_mut().poll(cx)
    })
    .await;
}

/// Never waits for queue space, so a steno send cannot stall the keyboard
/// task. A dropped report can lose or merge a stroke on the host; the next
/// report still restates every held key because steno reports are absolute.
pub(crate) fn try_send_hid_report(report: Report) {
    if let Some((_, ch)) = active_report_channel() {
        let _ = ch.try_send(maybe_mute(report));
    }
}

// Hosts only send lock LEDs when they change. Keep the last report for each live host.
#[cfg(not(feature = "_no_usb"))]
static USB_LEDS: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "_ble")]
static BLE_LEDS: [AtomicU8; crate::TOTAL_BLE_PROFILES] = [const { AtomicU8::new(0) }; crate::TOTAL_BLE_PROFILES];

#[cfg(feature = "_ble")]
pub(crate) fn set_ble_led_indicator(profile: u8, indicator: LedIndicator) {
    if let Some(slot) = BLE_LEDS.get(profile as usize) {
        slot.store(indicator.into_bits(), Ordering::Relaxed);
    }
    if active_transport() == Some(ConnectionType::Ble) && current_profile() == profile {
        publish_event(LedIndicatorEvent::new(indicator));
    }
}

#[cfg(not(feature = "_no_usb"))]
pub(crate) fn set_usb_led_indicator(indicator: LedIndicator) {
    USB_LEDS.store(indicator.into_bits(), Ordering::Relaxed);
    if active_transport() == Some(ConnectionType::Usb) {
        publish_event(LedIndicatorEvent::new(indicator));
    }
}

/// Latest status of one split peripheral. Kept here so host services can read it at any
/// time, even if no host was connected when it changed. Peripherals that don't report
/// battery stay `Unavailable`.
#[cfg(feature = "split")]
struct PeripheralSlot {
    connected: bool,
    pending_release: bool,
    battery: BatteryStatus,
    matrix: crate::split::PeripheralMatrixConfig,
}

#[cfg(feature = "split")]
struct PeripheralSlots {
    slots: [PeripheralSlot; crate::NUM_SPLIT_PERIPHERALS],
    /// Wakes `Keyboard` when any slot's `pending_release` transitions to `true`.
    keyboard_waker: WakerRegistration,
}

#[cfg(feature = "split")]
static PERIPHERAL_SLOTS: Mutex<RawMutex, RefCell<PeripheralSlots>> = Mutex::new(RefCell::new(PeripheralSlots {
    slots: [const {
        PeripheralSlot {
            connected: false,
            pending_release: false,
            battery: BatteryStatus::Unavailable,
            matrix: crate::split::PeripheralMatrixConfig {
                rows: 0,
                cols: 0,
                row_offset: 0,
                col_offset: 0,
            },
        }
    }; crate::NUM_SPLIT_PERIPHERALS],
    keyboard_waker: WakerRegistration::new(),
}));

/// Record peripheral `id`'s matrix placement in the central's keymap.
#[cfg(feature = "split")]
pub(crate) fn set_peripheral_matrix(id: usize, matrix: crate::split::PeripheralMatrixConfig) {
    PERIPHERAL_SLOTS.lock(|state| {
        if let Some(slot) = state.borrow_mut().slots.get_mut(id) {
            slot.matrix = matrix;
        }
    });
}

/// Wait until a disconnected peripheral has a pending key release and return its `(id, matrix)`.
#[cfg(feature = "split")]
pub(crate) async fn wait_pending_peripheral_release() -> (usize, crate::split::PeripheralMatrixConfig) {
    poll_fn(|cx| {
        PERIPHERAL_SLOTS.lock(|state| {
            let mut state = state.borrow_mut();
            if let Some((id, slot)) = state.slots.iter().enumerate().find(|(_, s)| s.pending_release) {
                return Poll::Ready((id, slot.matrix));
            }
            state.keyboard_waker.register(cx.waker());
            Poll::Pending
        })
    })
    .await
}

/// Mark peripheral `id`'s disconnect release complete.
#[cfg(feature = "split")]
pub(crate) fn clear_peripheral_pending_release(id: usize) {
    PERIPHERAL_SLOTS.lock(|state| {
        if let Some(slot) = state.borrow_mut().slots.get_mut(id) {
            slot.pending_release = false;
        }
    });
}

/// Latch peripheral `id`'s connected state and broadcast the change.
#[cfg(feature = "split")]
pub(crate) fn set_peripheral_connected(id: usize, connected: bool) {
    let changed = PERIPHERAL_SLOTS.lock(|state| {
        let mut state = state.borrow_mut();
        let Some(slot) = state.slots.get_mut(id) else {
            return false;
        };
        if slot.connected == connected {
            return false;
        }
        slot.connected = connected;
        if !connected {
            slot.pending_release = true;
            state.keyboard_waker.wake();
        }
        true
    });
    if changed {
        publish_event(PeripheralConnectedEvent { id, connected });
    }
}

/// Latch peripheral `id`'s battery status and broadcast the change.
#[cfg(feature = "split")]
pub(crate) fn set_peripheral_battery(id: usize, battery: BatteryStatus) {
    let changed = PERIPHERAL_SLOTS.lock(|state| {
        let mut state = state.borrow_mut();
        let Some(slot) = state.slots.get_mut(id) else {
            return false;
        };
        if slot.battery == battery {
            return false;
        }
        slot.battery = battery;
        true
    });
    if changed {
        publish_event(PeripheralBatteryEvent {
            id,
            state: BatteryStatusEvent(battery),
        });
    }
}

/// Latest battery status reported by peripheral `id`.
#[cfg(feature = "split")]
pub(crate) fn current_peripheral_battery_status(id: usize) -> Option<BatteryStatus> {
    PERIPHERAL_SLOTS.lock(|state| state.borrow().slots.get(id).map(|slot| slot.battery))
}

/// Latest snapshot for peripheral `id`, or `None` when `id` is out of range.
#[cfg(all(feature = "split", feature = "rynk"))]
pub(crate) fn current_peripheral_status(id: usize) -> Option<PeripheralStatus> {
    PERIPHERAL_SLOTS.lock(|state| {
        state.borrow().slots.get(id).map(|s| PeripheralStatus {
            connected: s.connected,
            battery: s.battery,
        })
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, OnceLock};

    use embassy_futures::select::{Either, select};
    use embassy_sync::channel::Channel;
    use embassy_time::{Duration, Timer};
    #[cfg(feature = "_ble")]
    use rmk_types::ble::{BleState, BleStatus};

    use super::{ConnectionType, UsbState, set_preferred_connection, set_usb_state};
    #[cfg(feature = "_ble")]
    use super::{select_ble_profile, set_ble_bonded, set_ble_state};
    use crate::event::{ConnectionStatusChangeEvent, EventSubscriber, SubscribableEvent};
    #[cfg(not(feature = "_no_usb"))]
    use crate::hid::MouseReport;
    use crate::hid::{KeyboardReport, Report};
    use crate::test_support::test_block_on as block_on;

    fn state_test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn reset_state() {
        crate::test_support::reset_connection_status();
        #[cfg(not(feature = "_no_usb"))]
        crate::channel::USB_REPORT_CHANNEL.clear();
        #[cfg(feature = "_ble")]
        crate::channel::BLE_REPORT_CHANNEL.clear();
    }

    fn pressed_keyboard_report() -> Report {
        Report::KeyboardReport(KeyboardReport {
            modifier: 0x02,
            reserved: 0,
            leds: 0,
            keycodes: [4, 0, 0, 0, 0, 0],
        })
    }

    fn assert_all_released(ch: &Channel<crate::RawMutex, Report, { crate::REPORT_CHANNEL_SIZE }>) {
        assert!(matches!(ch.try_receive(), Ok(Report::KeyboardReport(r))
            if r.modifier == 0 && r.reserved == 0 && r.leds == 0 && r.keycodes == [0; 6]));
        assert!(matches!(ch.try_receive(), Ok(Report::MouseReport(r))
            if r.buttons == 0 && r.x == 0 && r.y == 0 && r.wheel == 0 && r.pan == 0));
        assert!(matches!(ch.try_receive(), Ok(Report::MediaKeyboardReport(r)) if r.usage_id == 0));
        assert!(matches!(ch.try_receive(), Ok(Report::SystemControlReport(r)) if r.usage_id == 0));
        #[cfg(feature = "steno")]
        assert!(matches!(ch.try_receive(), Ok(Report::StenoReport(r)) if r.keys == [0; 8]));
        assert!(ch.try_receive().is_err());
    }

    #[test]
    fn preferred_transport_change_publishes_status_event() {
        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_usb_state(UsbState::Configured);
        let mut sub = ConnectionStatusChangeEvent::subscriber();

        set_preferred_connection(ConnectionType::Ble);

        let event = block_on(sub.next_event());
        assert_eq!(event.0.preferred, ConnectionType::Ble);
    }

    #[test]
    fn usb_state_change_publishes_status_event() {
        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        let mut sub = ConnectionStatusChangeEvent::subscriber();

        set_usb_state(UsbState::Configured);

        let event = block_on(sub.next_event());
        assert_eq!(event.0.usb, UsbState::Configured);
    }

    #[test]
    fn unchanged_status_does_not_publish_event() {
        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_usb_state(UsbState::Configured);
        let mut sub = ConnectionStatusChangeEvent::subscriber();

        // Re-setting the same value should not publish.
        set_usb_state(UsbState::Configured);

        match block_on(select(Timer::after(Duration::from_millis(1)), sub.next_event())) {
            Either::First(_) => {}
            Either::Second(event) => panic!("unexpected status change event: {:?}", event),
        }
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn only_a_connected_profile_is_suspended() {
        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        super::set_ble_host_suspended(0, true);
        assert!(!super::current_ble_status().suspended);

        set_ble_state(0, BleState::Connected);
        let mut sub = ConnectionStatusChangeEvent::subscriber();
        super::set_ble_host_suspended(0, true);
        assert!(block_on(sub.next_event()).0.ble[0].suspended);

        set_ble_state(0, BleState::Inactive);
        assert!(!super::current_ble_status().suspended);
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn each_profile_update_publishes_a_status_event() {
        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        let mut sub = ConnectionStatusChangeEvent::subscriber();

        for profile in [1, 2] {
            select_ble_profile(profile);
        }

        for profile in [1, 2] {
            assert_eq!(block_on(sub.next_event()).0.selected, profile);
        }
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn profile_update_changes_only_its_entry_and_keeps_the_route() {
        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_preferred_connection(ConnectionType::Ble);
        set_ble_state(0, BleState::Connected);
        crate::channel::BLE_REPORT_CHANNEL
            .try_send(pressed_keyboard_report())
            .unwrap();

        set_ble_state(1, BleState::Connected);
        set_ble_bonded(1, true);

        let status = super::current_connection_status();
        assert_eq!(
            status.ble[1],
            BleStatus {
                state: BleState::Connected,
                bonded: true,
                suspended: false,
            }
        );
        assert_eq!(
            status.selected_profile(),
            BleStatus {
                state: BleState::Connected,
                bonded: false,
                suspended: false,
            }
        );
        assert!(
            matches!(crate::channel::BLE_REPORT_CHANNEL.try_receive(), Ok(Report::KeyboardReport(r)) if r.modifier == 0x02)
        );
    }

    #[cfg(not(feature = "_no_usb"))]
    #[test]
    fn flipping_away_from_active_clears_stale_reports_and_queues_all_up() {
        use crate::channel::USB_REPORT_CHANNEL;

        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_usb_state(UsbState::Configured);
        assert_eq!(super::active_transport(), Some(ConnectionType::Usb));

        for report in [
            pressed_keyboard_report(),
            Report::MouseReport(MouseReport {
                buttons: 1,
                ..Default::default()
            }),
            Report::MediaKeyboardReport(usbd_hid::descriptor::MediaKeyboardReport { usage_id: 0xE9 }),
        ] {
            USB_REPORT_CHANNEL.try_send(report).unwrap();
        }

        set_usb_state(UsbState::Disabled);
        assert!(super::active_transport().is_none());
        assert_all_released(&USB_REPORT_CHANNEL);
    }

    #[cfg(not(feature = "_no_usb"))]
    #[test]
    fn blocked_send_drops_report_after_transport_change() {
        use embassy_futures::join::join;

        use super::send_hid_report;
        use crate::channel::USB_REPORT_CHANNEL;

        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_usb_state(UsbState::Configured);

        for _ in 0..crate::REPORT_CHANNEL_SIZE {
            USB_REPORT_CHANNEL
                .try_send(pressed_keyboard_report())
                .expect("channel should have capacity while filling");
        }

        block_on(join(
            send_hid_report(Report::KeyboardReport(KeyboardReport::default())),
            async {
                Timer::after(Duration::from_millis(1)).await;
                set_usb_state(UsbState::Disabled);
            },
        ));

        assert_all_released(&USB_REPORT_CHANNEL);
    }

    #[cfg(not(feature = "_no_usb"))]
    #[test]
    fn muted_hid_reports_are_empty() {
        use super::{MediaKeyboardReport, SystemControlReport, send_hid_report, set_hid_reports_muted};
        use crate::channel::USB_REPORT_CHANNEL;

        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_usb_state(UsbState::Configured);
        USB_REPORT_CHANNEL.clear();

        set_hid_reports_muted(true);
        for report in [
            pressed_keyboard_report(),
            Report::MouseReport(MouseReport {
                buttons: 1,
                x: 2,
                y: 3,
                wheel: 4,
                pan: 5,
            }),
            Report::MediaKeyboardReport(MediaKeyboardReport { usage_id: 0xe9 }),
            Report::SystemControlReport(SystemControlReport { usage_id: 0x82 }),
        ] {
            block_on(send_hid_report(report));
        }
        #[cfg(feature = "steno")]
        super::try_send_hid_report(Report::StenoReport(crate::hid::StenoReport { keys: [1; 8] }));
        set_hid_reports_muted(false);
        assert_all_released(&USB_REPORT_CHANNEL);

        block_on(send_hid_report(pressed_keyboard_report()));
        assert!(matches!(USB_REPORT_CHANNEL.try_receive(), Ok(Report::KeyboardReport(r)) if r.keycodes[0] == 4));
    }

    /// Switching between two connected profiles keeps BLE active, so the profile must cancel the send too.
    #[cfg(feature = "_ble")]
    #[test]
    fn blocked_send_drops_report_after_profile_switch() {
        use embassy_futures::join::join;

        use super::send_hid_report;
        use crate::channel::BLE_REPORT_CHANNEL;

        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_ble_state(0, BleState::Connected);
        set_ble_state(1, BleState::Connected);

        for _ in 0..crate::REPORT_CHANNEL_SIZE {
            BLE_REPORT_CHANNEL
                .try_send(pressed_keyboard_report())
                .expect("channel should have capacity while filling");
        }

        block_on(join(send_hid_report(pressed_keyboard_report()), async {
            Timer::after(Duration::from_millis(1)).await;
            // What `ProfileManager::switch_profile` does.
            select_ble_profile(1);
            BLE_REPORT_CHANNEL.clear();
        }));

        assert!(BLE_REPORT_CHANNEL.try_receive().is_err());
    }

    #[cfg(all(not(feature = "_no_usb"), feature = "_ble"))]
    #[test]
    fn usb_preference_flip_releases_previous_ble_transport() {
        use crate::channel::BLE_REPORT_CHANNEL;

        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_preferred_connection(ConnectionType::Usb);
        set_ble_state(0, BleState::Connected);
        assert_eq!(super::active_transport(), Some(ConnectionType::Ble));

        BLE_REPORT_CHANNEL
            .try_send(pressed_keyboard_report())
            .expect("BLE report channel should have capacity for sentinel");

        set_usb_state(UsbState::Configured);
        assert_eq!(super::active_transport(), Some(ConnectionType::Usb));
        assert_all_released(&BLE_REPORT_CHANNEL);
    }

    #[cfg(not(feature = "_no_usb"))]
    #[test]
    fn blocked_send_enqueues_when_transport_stays_active() {
        use embassy_futures::join::join;

        use super::send_hid_report;
        use crate::channel::USB_REPORT_CHANNEL;

        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_usb_state(UsbState::Configured);

        for _ in 0..crate::REPORT_CHANNEL_SIZE {
            USB_REPORT_CHANNEL
                .try_send(Report::KeyboardReport(KeyboardReport::default()))
                .expect("channel should have capacity while filling");
        }

        block_on(join(
            send_hid_report(Report::KeyboardReport(KeyboardReport::default())),
            async {
                Timer::after(Duration::from_millis(1)).await;
                let _ = USB_REPORT_CHANNEL.try_receive();
            },
        ));

        assert_eq!(USB_REPORT_CHANNEL.len(), crate::REPORT_CHANNEL_SIZE);
    }

    #[cfg(all(feature = "_ble", not(feature = "_no_usb")))]
    #[test]
    fn lock_leds_follow_active_host_and_clear_on_disconnect() {
        use rmk_types::led_indicator::LedIndicator;

        use super::{set_ble_led_indicator, set_usb_led_indicator, toggle_preferred_connection};
        use crate::event::{LedIndicatorEvent, StateEvent};

        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_usb_state(UsbState::Configured);
        set_usb_led_indicator(LedIndicator::CAPS_LOCK);
        set_ble_state(0, BleState::Connected);
        set_ble_led_indicator(0, LedIndicator::NUM_LOCK);
        set_ble_state(1, BleState::Connected);
        set_ble_led_indicator(1, LedIndicator::SCROLL_LOCK);
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::CAPS_LOCK);

        toggle_preferred_connection();
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::NUM_LOCK);
        set_usb_led_indicator(LedIndicator::COMPOSE);
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::NUM_LOCK);
        select_ble_profile(1);
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::SCROLL_LOCK);
        select_ble_profile(0);
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::NUM_LOCK);

        set_ble_state(0, BleState::Inactive);
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::COMPOSE);
        set_ble_state(0, BleState::Connected);
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::default());
        set_usb_state(UsbState::Enabled);
        set_usb_state(UsbState::Configured);
        toggle_preferred_connection();
        assert_eq!(LedIndicatorEvent::current().0, LedIndicator::default());
    }
}
