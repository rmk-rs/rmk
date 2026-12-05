use core::cell::{Cell, RefCell};
use core::future::{Future, poll_fn};
use core::pin::pin;
use core::sync::atomic::{AtomicU8, Ordering};
use core::task::Poll;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_sync::watch::{Receiver, Watch};
#[cfg(feature = "split")]
use rmk_types::battery::BatteryStatus;
use rmk_types::ble::BleState;
#[cfg(feature = "_ble")]
use rmk_types::ble::BleStatus;
use rmk_types::connection::{ConnectionStatus, ConnectionType, UsbState};
use rmk_types::led_indicator::LedIndicator;
#[cfg(all(feature = "split", feature = "rynk"))]
use rmk_types::protocol::rynk::PeripheralStatus;

#[cfg(feature = "split")]
use crate::event::{BatteryStatusEvent, PeripheralBatteryEvent, PeripheralConnectedEvent};
use crate::event::{
    ConnectionStatusChangeEvent, LedIndicatorEvent, SleepState, SleepStateEvent, SubscribableEvent, publish_event,
};
use crate::hid::{HidReaderTrait, Report};
use crate::{RawMutex, SLEEP_STATE_EVENT_SUB_SIZE};

/// Timestamp of the last key action, the value is the number of seconds since the boot.
#[cfg(feature = "_ble")]
pub(crate) static LAST_KEY_TIMESTAMP: Watch<RawMutex, u32, { crate::NUM_HOST_LINKS }> = Watch::new();

/// LED states for the keyboard HID report (updated by `run_led_reader`).
pub(crate) static LOCK_LED_STATES: AtomicU8 = AtomicU8::new(0u8);

/// Read the current host-driven lock LED state as a typed [`LedIndicator`].
pub(crate) fn current_led_indicator() -> LedIndicator {
    LedIndicator::from_bits(LOCK_LED_STATES.load(Ordering::Relaxed))
}

/// Single source of truth for transport state and routing. All writes go
/// through the mutator helpers below so the active-output cascade runs and
/// change events fire on every transition.
static CONNECTION_STATUS: Mutex<RawMutex, RefCell<ConnectionStatus>> =
    Mutex::new(RefCell::new(ConnectionStatus::new()));

/// Per profile, whether its host sent HID suspend.
static BLE_HOST_SUSPENDED: Mutex<RawMutex, Cell<[bool; crate::TOTAL_BLE_PROFILES]>> =
    Mutex::new(Cell::new([false; crate::TOTAL_BLE_PROFILES]));
static BLE_HOST_SUSPENDED_CHANGED: Signal<RawMutex, ()> = Signal::new();

pub(crate) fn active_transport() -> Option<ConnectionType> {
    CONNECTION_STATUS.lock(|c| c.borrow().decide_active())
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

/// The node's sleep state. Each node has one writer: its sleep manager, or
/// the node it follows (see the `sleep` module).
static SLEEP_STATE: Watch<RawMutex, SleepStateEvent, SLEEP_STATE_EVENT_SUB_SIZE> =
    Watch::new_with(SleepStateEvent(SleepState::Active));

/// The node's current sleep state.
pub fn current_sleep_state() -> SleepState {
    SLEEP_STATE.try_get().expect("SLEEP_STATE starts with a value").0
}

/// Publish `state` if it differs from the current one. Only the `sleep` module
/// calls this.
pub(crate) fn set_sleep_state(state: SleepState) {
    if current_sleep_state() != state {
        debug!("Sleep state: {:?}", state);
        SLEEP_STATE.sender().send(SleepStateEvent(state));
    }
}

/// Number of parts not ready for `system_off`: live [`NotReadyForSystemOff`]s
/// outside [`NotReadyForSystemOff::ready_while`].
static SYSTEM_OFF_NOT_READY: Mutex<RawMutex, Cell<u16>> = Mutex::new(Cell::new(0));

/// Signaled when the last part gets ready.
static SYSTEM_OFF_READY: Signal<RawMutex, ()> = Signal::new();

fn count_not_ready(delta: i16) {
    let ready = SYSTEM_OFF_NOT_READY.lock(|n| {
        n.set(n.get().wrapping_add_signed(delta));
        n.get() == 0
    });
    if ready {
        SYSTEM_OFF_READY.signal(());
    }
}

/// Keeps the chip out of `system_off` while held. Hold one until your part is
/// ready for the chip to power off and reset on wake: its work is done, and a
/// wake source is armed. A part that waits armed for a wake-up, such as a
/// matrix in `wait_for_key`, holds one for good and wraps that wait in
/// [`ready_while`](Self::ready_while).
#[derive(Debug)]
#[must_use = "dropping it releases it at once"]
pub struct NotReadyForSystemOff(());

impl NotReadyForSystemOff {
    /// Take it in thread mode, never from an interrupt executor: the chip
    /// powers off in the same step it finds every part ready.
    pub fn acquire() -> Self {
        count_not_ready(1);
        Self(())
    }

    /// For a `part` that is never ready. With `system_off` enabled, logs that
    /// it keeps the chip on, so the reason is easy to find.
    pub fn forever(part: &'static str) -> Self {
        if crate::SYSTEM_OFF_ENABLED {
            warn!("system_off disabled: {} keeps the chip on", part);
        }
        Self::acquire()
    }

    /// Count this part as ready for `system_off` while `armed` waits, and not
    /// ready again once it completes or is dropped. `armed` must arm the
    /// part's wake-up by the time its first poll returns `Pending`, as
    /// embassy-nrf's `Input::wait_for_high` and `wait_for_low` do. To wait on
    /// several pins, wrap their combined wait (such as `select_array`) once.
    pub async fn ready_while<F: Future>(&mut self, armed: F) -> F::Output {
        struct Ready;
        impl Drop for Ready {
            fn drop(&mut self) {
                count_not_ready(1);
            }
        }
        // Counted down and `armed` polled in the same step, so no task sees
        // the part ready before its wake-up is armed.
        count_not_ready(-1);
        let _ready = Ready;
        armed.await
    }
}

impl Drop for NotReadyForSystemOff {
    fn drop(&mut self) {
        count_not_ready(-1);
    }
}

/// Resolves once every part is ready for `system_off`, in the same step as
/// the check, so the caller can power off before any other task runs.
pub(crate) async fn system_off_ready() {
    while SYSTEM_OFF_NOT_READY.lock(Cell::get) > 0 {
        SYSTEM_OFF_READY.wait().await;
    }
}

impl SubscribableEvent for SleepStateEvent {
    type Subscriber = Receiver<'static, RawMutex, SleepStateEvent, SLEEP_STATE_EVENT_SUB_SIZE>;

    /// Subscribe to the sleep state changes after the current one.
    fn subscriber() -> Self::Subscriber {
        let mut rx = SLEEP_STATE.receiver().expect(
            "Failed to create subscriber for sleep_state. Increase 'subs' in keyboard.toml [event.sleep_state].",
        );
        // Mark the current state seen, so `changed()` waits for the next one.
        rx.try_get();
        rx
    }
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

/// Read-modify-write the connection status atomically.
pub(crate) fn update_status(f: impl FnOnce(&mut ConnectionStatus)) {
    let Some((prev, new)) = CONNECTION_STATUS.lock(|c| {
        let mut c = c.borrow_mut();
        let prev = c.clone();
        f(&mut c);
        (prev != *c).then(|| (prev, c.clone()))
    }) else {
        return;
    };

    let prev_active = prev.decide_active();
    let new_active = new.decide_active();

    if prev_active != new_active
        && let Some(prev_active) = prev_active
    {
        // Drain after the commit so any producer racing past the mutex reads
        // the new state and routes to the new channel rather than the one
        // about to be cleared.
        crate::channel::clear_and_release_report_channel(prev_active);
    }

    publish_event(ConnectionStatusChangeEvent(new));
}

pub fn set_usb_state(s: UsbState) {
    update_status(|c| c.usb = s);
}

/// A host's suspend belongs to one connection, and every state change starts
/// or ends one.
pub(crate) fn set_ble_state(profile: u8, state: BleState) {
    // Cleared ahead of the status event, so its subscribers read it cleared.
    BLE_HOST_SUSPENDED.lock(|s| {
        let mut suspended = s.get();
        suspended[profile as usize] = false;
        s.set(suspended);
    });
    update_status(|c| c.ble[profile as usize].state = state);
}

/// Record HID suspend (`true`) or resume (`false`) from the host on `profile`.
/// Ignored unless the profile is `Connected`.
pub(crate) fn set_ble_host_suspended(profile: u8, suspended: bool) {
    let connected = CONNECTION_STATUS.lock(|c| c.borrow().ble[profile as usize].state == BleState::Connected);
    let next = suspended && connected;
    let changed = BLE_HOST_SUSPENDED.lock(|s| {
        let mut all = s.get();
        if all[profile as usize] == next {
            return false;
        }
        all[profile as usize] = next;
        s.set(all);
        true
    });
    if changed {
        BLE_HOST_SUSPENDED_CHANGED.signal(());
    }
}

pub(crate) fn ble_host_suspended(profile: u8) -> bool {
    BLE_HOST_SUSPENDED.lock(|s| s.get()[profile as usize])
}

pub(crate) async fn ble_host_suspended_changed() {
    BLE_HOST_SUSPENDED_CHANGED.wait().await;
}

#[cfg(any(test, feature = "std"))]
pub(crate) fn reset_ble_host_suspended() {
    BLE_HOST_SUSPENDED.lock(|s| s.set([false; crate::TOTAL_BLE_PROFILES]));
    BLE_HOST_SUSPENDED_CHANGED.reset();
}

pub(crate) fn set_ble_bonded(profile: u8, bonded: bool) {
    update_status(|c| c.ble[profile as usize].bonded = bonded);
}

pub(crate) fn select_ble_profile(profile: u8) {
    update_status(|c| c.selected = profile);
}

/// Persistence is the caller's responsibility: `storage::store` the new
/// `ConnectionType`.
pub(crate) fn set_preferred_connection(t: ConnectionType) {
    update_status(|c| c.preferred = t);
}

/// Flip preferred transport (USB <-> BLE) and return the new preference.
/// Persistence is the caller's responsibility.
#[cfg(all(feature = "_ble", not(feature = "_no_usb")))]
pub(crate) fn toggle_preferred_connection() -> ConnectionType {
    let mut new = ConnectionType::Usb;
    update_status(|c| {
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

/// Reports generated while no transport is selected are dropped on the floor.
pub(crate) async fn send_hid_report(report: Report) {
    let Some((transport, ch)) = active_report_channel() else {
        return;
    };
    // A BLE profile switch keeps the transport, but the report must not reach the new host.
    #[cfg(feature = "_ble")]
    let profile = current_profile();

    let mut send = pin!(ch.send(report));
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
        let _ = ch.try_send(report);
    }
}

/// Drain LED indicator OUT reports from `reader` and republish them as
/// [`LedIndicatorEvent`]s whenever `kind` is the active output transport.
pub(crate) async fn run_led_reader<R: HidReaderTrait<ReportType = LedIndicator>>(
    reader: &mut R,
    kind: ConnectionType,
) -> ! {
    loop {
        match reader.read_report().await {
            Ok(led_indicator) => {
                info!("Got led indicator");
                if active_transport() == Some(kind) {
                    LOCK_LED_STATES.store(led_indicator.into_bits(), Ordering::Relaxed);
                    publish_event(LedIndicatorEvent::new(led_indicator));
                }
            }
            Err(e) => {
                debug!("Read HID LED indicator error: {:?}", e);
                embassy_time::Timer::after_millis(1000).await;
            }
        }
    }
}

/// Latest status of one split peripheral. Kept here so host services can read it at any
/// time, even if no host was connected when it changed. Peripherals that don't report
/// battery stay `Unavailable`.
#[cfg(feature = "split")]
#[derive(Copy, Clone, PartialEq, Eq)]
struct PeripheralSlot {
    connected: bool,
    battery: BatteryStatus,
}

#[cfg(feature = "split")]
static PERIPHERAL_SLOTS: Mutex<RawMutex, Cell<[PeripheralSlot; crate::NUM_SPLIT_PERIPHERALS]>> = Mutex::new(Cell::new(
    [PeripheralSlot {
        connected: false,
        battery: BatteryStatus::Unavailable,
    }; crate::NUM_SPLIT_PERIPHERALS],
));

#[cfg(feature = "split")]
fn update_peripheral_slot(id: usize, f: impl FnOnce(&mut PeripheralSlot)) -> bool {
    PERIPHERAL_SLOTS.lock(|slots| {
        let mut all = slots.get();
        let Some(slot) = all.get_mut(id) else {
            return false;
        };
        let prev = *slot;
        f(slot);
        if *slot == prev {
            return false;
        }
        slots.set(all);
        true
    })
}

/// Latch peripheral `id`'s connected state and broadcast the change.
#[cfg(feature = "split")]
pub(crate) fn set_peripheral_connected(id: usize, connected: bool) {
    if update_peripheral_slot(id, |s| s.connected = connected) {
        publish_event(PeripheralConnectedEvent { id, connected });
    }
}

/// Latch peripheral `id`'s battery status and broadcast the change.
#[cfg(feature = "split")]
pub(crate) fn set_peripheral_battery(id: usize, battery: BatteryStatus) {
    if update_peripheral_slot(id, |s| s.battery = battery) {
        publish_event(PeripheralBatteryEvent {
            id,
            state: BatteryStatusEvent(battery),
        });
    }
}

/// Latest battery status reported by peripheral `id`.
#[cfg(feature = "split")]
pub(crate) fn current_peripheral_battery_status(id: usize) -> Option<BatteryStatus> {
    PERIPHERAL_SLOTS.lock(|slots| slots.get().get(id).map(|slot| slot.battery))
}

/// Latest snapshot for peripheral `id`, or `None` when `id` is out of range.
#[cfg(all(feature = "split", feature = "rynk"))]
pub(crate) fn current_peripheral_status(id: usize) -> Option<PeripheralStatus> {
    PERIPHERAL_SLOTS.lock(|slots| {
        slots.get().get(id).map(|s| PeripheralStatus {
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
    fn a_reconnect_starts_with_the_host_awake() {
        let _guard = state_test_lock().lock().unwrap();
        reset_state();
        set_ble_state(0, BleState::Connected);
        super::set_ble_host_suspended(0, true);
        set_ble_state(0, BleState::Inactive);
        set_ble_state(0, BleState::Connected);
        assert!(!super::ble_host_suspended(0));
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
                bonded: true
            }
        );
        assert_eq!(
            status.selected_profile(),
            BleStatus {
                state: BleState::Connected,
                bonded: false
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

    #[test]
    fn system_off_is_ready_once_the_last_part_is_ready() {
        use embassy_futures::poll_once;

        use super::{NotReadyForSystemOff, system_off_ready};

        let _lock = state_test_lock().lock().unwrap();
        assert!(poll_once(system_off_ready()).is_ready());

        let first = NotReadyForSystemOff::acquire();
        let second = NotReadyForSystemOff::acquire();
        let mut ready = core::pin::pin!(system_off_ready());
        drop(first);
        assert!(poll_once(ready.as_mut()).is_pending(), "one part is still not ready");

        drop(second);
        assert!(poll_once(ready.as_mut()).is_ready());
    }

    #[test]
    fn a_part_is_ready_for_system_off_only_while_it_waits_armed() {
        use embassy_futures::poll_once;
        use embassy_sync::signal::Signal;

        use super::{NotReadyForSystemOff, system_off_ready};
        use crate::RawMutex;

        let _lock = state_test_lock().lock().unwrap();
        let key = Signal::<RawMutex, ()>::new();
        let mut not_ready = NotReadyForSystemOff::acquire();
        assert!(poll_once(system_off_ready()).is_pending());

        {
            let mut wait = core::pin::pin!(not_ready.ready_while(key.wait()));
            assert!(poll_once(wait.as_mut()).is_pending());
            assert!(poll_once(system_off_ready()).is_ready(), "waiting armed");
            key.signal(());
            assert!(poll_once(wait.as_mut()).is_ready());
        }
        assert!(poll_once(system_off_ready()).is_pending(), "scanning after the key");

        // A scan task cancelled mid-wait disarms its pins.
        {
            let mut wait = core::pin::pin!(not_ready.ready_while(key.wait()));
            assert!(poll_once(wait.as_mut()).is_pending());
        }
        assert!(poll_once(system_off_ready()).is_pending(), "wait dropped");
    }
}
