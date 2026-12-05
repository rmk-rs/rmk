//! Keyboard sleep state.
//!
//! Each node has one writer of its [`SleepState`]: its sleep manager, or the
//! node it follows. Modules read the state from [`SleepStateEvent`] or subscribe
//! to it; most only ask [`SleepState::is_sleeping`].
//!
//! A unibody keyboard or split central runs [`run_sleep_manager`], which derives
//! the state from the time since the last activity and whether a host listens.
//! A BLE split peripheral runs [`run_peripheral_sleep_manager`]: while linked it
//! takes the central's last state, unlinked it derives its own. A serial
//! peripheral is always linked and takes the central's state directly, and a
//! dongle takes its keyboard's.

use core::cell::Cell;

use embassy_futures::select::{select, select3};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
#[cfg(all(feature = "split", feature = "_ble"))]
use futures::{FutureExt, select_biased};
use rmk_types::ble::BleState;
use rmk_types::connection::{ConnectionType, UsbState};

#[cfg(all(feature = "split", feature = "_ble"))]
use crate::event::{CentralConnectedEvent, KeyboardEvent};
use crate::event::{
    ConnectionStatusChangeEvent, EventSubscriber, SleepState, SleepStateEvent, SubscribableEvent, publish_event,
};
use crate::state::{ble_host_suspended, ble_host_suspended_changed, current_connection_status};
use crate::{OFF_TIMEOUT_SECONDS, RawMutex, SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS};

/// Time without activity after which the user counts as paused.
const IDLE_AFTER: Duration = Duration::from_secs(5);

/// Time without activity after which a listening host's keyboard sleeps; set
/// in `keyboard.toml`, where 0 turns it off.
const SLEEP_AFTER: Option<Duration> = match SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS {
    0 => None,
    secs => Some(Duration::from_secs(secs as u64)),
};

/// Time without activity after which a keyboard off USB power turns its radio
/// off; set in `keyboard.toml`, where 0 disables it.
const OFF_AFTER: Option<Duration> = match OFF_TIMEOUT_SECONDS {
    0 => None,
    secs => Some(Duration::from_secs(secs as u64)),
};

/// When the user last typed or moved a pointer on a unibody keyboard or split central.
static LAST_ACTIVITY: Mutex<RawMutex, Cell<Instant>> = Mutex::new(Cell::new(Instant::from_ticks(0)));
/// Whether a matrix key is held down on a unibody keyboard or either half of a
/// split one. Off waits for the release: once the split link is down, a
/// peripheral key's release can't reach the central.
static KEY_HELD: Mutex<RawMutex, Cell<bool>> = Mutex::new(Cell::new(false));
/// Makes the manager derive the state again.
static WAKE_MANAGER: Signal<RawMutex, ()> = Signal::new();
/// The state the central last sent over the split link.
#[cfg(all(feature = "split", feature = "_ble"))]
static CENTRAL_STATE: Signal<RawMutex, SleepState> = Signal::new();

const _: () = core::assert!(
    !crate::SYSTEM_OFF_ENABLED || OFF_AFTER.is_some(),
    "keyboard.toml: [rmk] system_off requires off_timeout_seconds > 0"
);
// `system_off` wakes the chip only through armed matrix pins.
#[cfg(not(feature = "async_matrix"))]
const _: () = core::assert!(
    !crate::SYSTEM_OFF_ENABLED,
    "keyboard.toml: [rmk] system_off requires the `async_matrix` feature"
);
#[cfg(not(any(
    feature = "nrf52840",
    feature = "nrf52833",
    feature = "nrf52832",
    feature = "nrf52820",
    feature = "nrf52811",
    feature = "nrf52810",
)))]
const _: () = core::assert!(
    !crate::SYSTEM_OFF_ENABLED,
    "keyboard.toml: [rmk] system_off is only supported on nRF52 chips"
);
// A display panel stays on through `system_off`.
#[cfg(feature = "display")]
const _: () = core::assert!(
    !crate::SYSTEM_OFF_ENABLED,
    "keyboard.toml: [rmk] system_off can't be used with the `display` feature"
);
// A serial split peripheral can't wake the central.
#[cfg(all(feature = "split", not(feature = "_ble")))]
const _: () = core::assert!(
    !crate::SYSTEM_OFF_ENABLED,
    "keyboard.toml: [rmk] system_off can't be used on a serial split keyboard"
);

/// Power the chip off once every part is ready for it; never resolves if
/// `system_off` is disabled. Only awaited while the node is Off. Waking up
/// resets the chip.
async fn system_off_when_ready() -> ! {
    #[cfg(any(
        feature = "nrf52840",
        feature = "nrf52833",
        feature = "nrf52832",
        feature = "nrf52820",
        feature = "nrf52811",
        feature = "nrf52810",
    ))]
    if crate::SYSTEM_OFF_ENABLED {
        crate::state::system_off_ready().await;
        embassy_nrf::pac::POWER.systemoff().write(|w| w.set_systemoff(true));
        // A debugger only emulates System OFF and keeps the CPU running.
        loop {
            core::hint::spin_loop();
        }
    }
    core::future::pending().await
}

/// Report keyboard activity: wake the keyboard up and restart the timeouts.
pub fn report_activity() {
    LAST_ACTIVITY.lock(|last| last.set(Instant::now()));
    WAKE_MANAGER.signal(());
}

/// Report a key event on a unibody keyboard or split central, and whether a
/// matrix key is held down after it.
pub(crate) fn report_key(any_held: bool) {
    KEY_HELD.lock(|held| held.set(any_held));
    report_activity();
}

/// The state after `paused` without activity, and the pause at which it next
/// changes without new input.
fn derive(
    paused: Duration,
    host_listening: bool,
    usb_unplugged: bool,
    sleep_after: Option<Duration>,
    off_after: Option<Duration>,
) -> (SleepState, Option<Duration>) {
    // USB power keeps the radio up.
    let off_after = off_after.filter(|_| usb_unplugged);
    if off_after.is_some_and(|t| paused >= t) {
        return (SleepState::Off, None);
    }
    // A sleep timeout below `IDLE_AFTER` goes straight from Active to Sleep.
    let idle_after = sleep_after.map_or(IDLE_AFTER, |t| t.min(IDLE_AFTER));
    let (state, next) = if paused < idle_after {
        (SleepState::Active, Some(idle_after))
    } else if !host_listening {
        // Without a listening host, nothing needs a fast response.
        (SleepState::Dormant, None)
    } else {
        match sleep_after {
            Some(t) if paused >= t => (SleepState::Sleep, None),
            next => (SleepState::Idle, next),
        }
    };
    (state, next.into_iter().chain(off_after).min())
}

/// The sleep manager of a unibody keyboard or split central, started by
/// `Keyboard::run`.
pub(crate) async fn run_sleep_manager() -> ! {
    // Subscribed before reading the connection status below so no change is lost.
    let mut connection_events = ConnectionStatusChangeEvent::subscriber();
    // The start counts as activity.
    report_activity();
    loop {
        let status = current_connection_status();
        let host_listening = match status.decide_active() {
            // The host being advertised to may connect any moment.
            None => status.selected_profile().state == BleState::Advertising,
            Some(ConnectionType::Usb) => status.usb != UsbState::Suspended,
            Some(ConnectionType::Ble) => !ble_host_suspended(status.selected),
        };
        let usb_unplugged = status.usb == UsbState::Disabled;
        let last_activity = LAST_ACTIVITY.lock(|last| last.get());
        let paused = Instant::now().saturating_duration_since(last_activity);
        // A held key defers Off; its release is activity and restarts the timeout.
        let off_after = OFF_AFTER.filter(|_| !KEY_HELD.lock(|held| held.get()));
        let (state, next_change) = derive(paused, host_listening, usb_unplugged, SLEEP_AFTER, off_after);
        publish_event(SleepStateEvent(state));
        let timer = Timer::at(next_change.map_or(Instant::MAX, |t| last_activity + t));
        match state {
            // Nothing but time ends Active: activity only moves the deadline,
            // which is read again once the timer fires.
            SleepState::Active => timer.await,
            // Off lasts until activity or USB power.
            SleepState::Off => {
                select3(
                    WAKE_MANAGER.wait(),
                    connection_events.next_event(),
                    system_off_when_ready(),
                )
                .await;
            }
            _ => {
                let host_change = select(connection_events.next_event(), ble_host_suspended_changed());
                select3(WAKE_MANAGER.wait(), host_change, timer).await;
            }
        }
    }
}

/// The sleep manager of a BLE split peripheral, started by `run_rmk_split_peripheral`.
/// Unlinked, it counts only its own key presses: pointing activity is filtered
/// and reported by the central's processors, which this half doesn't run.
#[cfg(all(feature = "split", feature = "_ble"))]
pub(crate) async fn run_peripheral_sleep_manager() -> ! {
    let mut keys = KeyboardEvent::subscriber();
    let mut link = CentralConnectedEvent::subscriber();
    // Local key activity on this half; used only while unlinked.
    let mut last_activity = Instant::now();
    // The central's state while linked.
    let mut linked: Option<SleepState> = None;
    loop {
        let (state, next_change) = match linked {
            Some(state) => (state, None),
            None => {
                let paused = Instant::now().saturating_duration_since(last_activity);
                // Unlinked, no host listens. A BLE peripheral can't detect USB
                // power, so it counts as unplugged.
                derive(paused, false, true, SLEEP_AFTER, OFF_AFTER)
            }
        };
        publish_event(SleepStateEvent(state));
        if state.is_off() {
            // The radio goes down, so nothing but a local key can end Off.
            select(keys.next_event(), system_off_when_ready()).await;
            // Forget the central's states: the link is gone or going.
            CENTRAL_STATE.reset();
            linked = None;
            last_activity = Instant::now();
            continue;
        }
        select_biased! {
            // Ahead of `link`, so a state that comes with the connect wins over the default.
            state = CENTRAL_STATE.wait().fuse() => linked = Some(state),
            _ = keys.next_event().fuse() => last_activity = Instant::now(),
            ev = link.next_event().fuse() => if ev.connected {
                // Until the central sends its state, assume its user is active.
                linked = linked.or(Some(SleepState::Active));
            } else if linked.take().is_some() {
                // The central's last activity is unknown, so count from the unlink.
                last_activity = Instant::now();
            },
            _ = Timer::at(next_change.map_or(Instant::MAX, |t| last_activity + t)).fuse() => {}
        }
    }
}

/// Waits until `f` holds for the sleep state.
#[cfg(feature = "_ble")]
pub(crate) async fn wait_for_sleep_state(f: impl Fn(SleepState) -> bool) {
    use crate::event::StateEvent;

    // Subscribe first, so a change made after the check below still wakes us.
    let mut changes = SleepStateEvent::subscriber();
    while !f(SleepStateEvent::current().0) {
        changes.next_event().await;
    }
}

/// Take the central's sleep state, received over the split link.
#[cfg(feature = "split")]
pub(crate) fn follow_central(state: SleepState) {
    #[cfg(feature = "_ble")]
    CENTRAL_STATE.signal(state);
    // A serial peripheral is always linked and runs no manager.
    #[cfg(not(feature = "_ble"))]
    publish_event(SleepStateEvent(state));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::StateEvent;
    use crate::test_support::test_block_on as block_on;

    /// Test builds have no host and no sleep timeout, so a paused keyboard is Dormant.
    fn sleeping() -> bool {
        SleepStateEvent::current().0 == SleepState::Dormant
    }

    #[test]
    fn state_and_next_change_follow_the_pause_the_host_usb_and_the_timeouts() {
        use SleepState::*;

        let secs = Duration::from_secs;
        // (paused, host listening, USB unplugged, sleep timeout, off timeout) -> (state, next change)
        let cases = [
            ((4, true, false, Some(20), None), (Active, Some(5))),
            ((5, true, false, Some(20), None), (Idle, Some(20))),
            ((20, true, false, Some(20), None), (Sleep, None)),
            ((5, false, false, Some(20), None), (Dormant, None)),
            ((1000, true, false, None, None), (Idle, None)),
            // A timeout below the idle time skips Idle.
            ((2, true, false, Some(3), None), (Active, Some(3))),
            ((3, true, false, Some(3), None), (Sleep, None)),
            // Off only on battery.
            ((5, false, true, Some(20), Some(60)), (Dormant, Some(60))),
            ((25, true, true, Some(20), Some(60)), (Sleep, Some(60))),
            ((60, true, true, Some(20), Some(60)), (Off, None)),
            ((60, false, false, Some(20), Some(60)), (Dormant, None)),
            ((1, true, true, Some(20), Some(3)), (Active, Some(3))),
            ((4, true, true, Some(20), Some(3)), (Off, None)),
        ];
        for ((paused, host, unplugged, sleep, off), (state, next)) in cases {
            assert_eq!(
                derive(secs(paused), host, unplugged, sleep.map(secs), off.map(secs)),
                (state, next.map(secs)),
                "{paused}s {host} {unplugged} {sleep:?} {off:?}"
            );
        }
    }

    /// The manager moves on by itself, on host changes, and on activity.
    #[test]
    fn manager_reacts_to_time_host_changes_and_activity() {
        use rmk_types::ble::BleState;

        use crate::state::{set_ble_host_suspended, set_ble_state, set_preferred_connection, set_usb_state};

        block_on(async {
            select(run_sleep_manager(), async {
                set_usb_state(UsbState::Configured);
                Timer::after_secs(6).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Idle);

                set_usb_state(UsbState::Suspended);
                Timer::after_millis(10).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Dormant,
                    "a host change is not activity"
                );

                set_usb_state(UsbState::Disabled);
                set_ble_state(0, BleState::Advertising);
                Timer::after_millis(10).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Idle,
                    "a host may connect while the keyboard advertises"
                );
                set_ble_state(0, BleState::Inactive);
                Timer::after_millis(10).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Dormant);

                set_preferred_connection(ConnectionType::Ble);
                set_ble_state(0, BleState::Connected);
                Timer::after_millis(10).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Idle);
                set_ble_host_suspended(0, true);
                Timer::after_millis(10).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Dormant,
                    "a suspended host does not listen"
                );
                set_ble_host_suspended(0, false);
                Timer::after_millis(10).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Idle);

                report_activity();
                Timer::after_millis(1).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Active);
            })
            .await;
        });
    }

    #[test]
    fn keyboard_reports_key_activity_to_its_sleep_manager() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::core_traits::Runnable;
        use crate::event::KeyboardEvent;
        use crate::keyboard::Keyboard;
        use crate::keymap::{KeyMap, KeymapData};

        block_on(async {
            let mut behavior = BehaviorConfig::default();
            let positional: PositionalConfig<1, 1> = PositionalConfig::default();
            let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);

            // `run` also starts the sleep manager.
            select(keyboard.run(), async {
                for pressed in [true, false, true, false] {
                    Timer::after_secs(3).await;
                    assert!(!sleeping(), "key activity must restart the timeout");
                    publish_event(KeyboardEvent::key(0, 0, pressed));
                    Timer::after_millis(1).await;
                }
                Timer::after_millis(5100).await;
                assert!(sleeping());
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(1).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Active,
                    "key activity must wake the keyboard"
                );
            })
            .await;
        });
    }

    /// Steady pointing motion keeps the keyboard awake even without key presses.
    #[test]
    fn pointing_activity_restarts_the_idle_timeout() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::core_traits::Runnable;
        use crate::event::{Axis, AxisEvent, AxisValType, PointingEvent};
        use crate::input_device::pointing::{PointingProcessor, PointingProcessorConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let roll = || PointingEvent {
            device_id: 0,
            axes: [
                AxisEvent {
                    typ: AxisValType::Rel,
                    axis: Axis::X,
                    value: 4,
                },
                AxisEvent {
                    typ: AxisValType::Rel,
                    axis: Axis::Y,
                    value: -3,
                },
                AxisEvent {
                    typ: AxisValType::Rel,
                    axis: Axis::Z,
                    value: 0,
                },
            ],
        };

        block_on(async {
            let mut behavior = BehaviorConfig::default();
            let positional: PositionalConfig<1, 1> = PositionalConfig::default();
            let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut processor = PointingProcessor::new(&keymap, PointingProcessorConfig::default());

            let script = async {
                // 9 s of steady rolling, no key ever.
                for _ in 0..3 {
                    Timer::after_secs(3).await;
                    assert!(!sleeping(), "ball motion must restart the timeout");
                    publish_event(roll());
                    // Let the processor pick the event up before the next check.
                    Timer::after_millis(1).await;
                }
            };

            select3(run_sleep_manager(), processor.run(), script).await;
        });
    }

    #[test]
    fn joystick_motion_keeps_awake_but_centered_samples_allow_sleep() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::core_traits::Runnable;
        use crate::event::{Axis, AxisEvent, AxisValType, PointingEvent};
        use crate::input_device::joystick::JoystickProcessor;
        use crate::keymap::{KeyMap, KeymapData};

        block_on(async {
            let mut behavior = BehaviorConfig::default();
            let positional: PositionalConfig<1, 1> = PositionalConfig::default();
            let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut processor = JoystickProcessor::new(7, [[1, 0], [0, 1]], [-100, 0], 10, &keymap);
            let sample = |device_id, x| PointingEvent {
                device_id,
                axes: [Axis::X, Axis::Y, Axis::Z].map(|axis| AxisEvent {
                    typ: AxisValType::Abs,
                    axis,
                    value: if matches!(axis, Axis::X) { x } else { 0 },
                }),
            };
            let script = async {
                for _ in 0..3 {
                    Timer::after_secs(3).await;
                    assert!(!sleeping(), "joystick motion must restart the timeout");
                    publish_event(sample(7, 200));
                    Timer::after_millis(1).await;
                }
                for _ in 0..3 {
                    Timer::after_secs(2).await;
                    // Bias and resolution turn this sample into zero output.
                    publish_event(sample(7, 105));
                    Timer::after_millis(1).await;
                }
                assert!(sleeping(), "centered samples must allow idle sleep");
                publish_event(sample(8, 200));
                Timer::after_millis(1).await;
                assert!(sleeping(), "another device must not wake this joystick");
                publish_event(sample(7, 200));
                Timer::after_millis(1).await;
                assert!(!sleeping(), "joystick motion must wake the keyboard");
            };
            select3(run_sleep_manager(), processor.run(), script).await;
        });
    }

    #[cfg(all(feature = "split", feature = "_ble"))]
    #[test]
    fn peripheral_takes_the_central_state_while_linked() {
        use crate::event::{Axis, AxisEvent, AxisValType, CentralConnectedEvent, KeyboardEvent, PointingEvent};

        block_on(async {
            select(run_peripheral_sleep_manager(), async {
                Timer::after_secs(6).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Dormant,
                    "unlinked, nobody listens"
                );
                publish_event(PointingEvent {
                    device_id: 0,
                    axes: [Axis::X, Axis::Y, Axis::Z].map(|axis| AxisEvent {
                        typ: AxisValType::Abs,
                        axis,
                        value: 0,
                    }),
                });
                Timer::after_millis(10).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Dormant,
                    "a centered joystick reports every scan"
                );
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Active,
                    "unlinked, local keys count"
                );

                publish_event(CentralConnectedEvent { connected: true });
                follow_central(SleepState::Sleep);
                Timer::after_millis(10).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Sleep);
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_secs(10).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Sleep,
                    "linked, only the central decides"
                );

                publish_event(CentralConnectedEvent { connected: false });
                Timer::after_millis(4900).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Active,
                    "the unlink restarts the clock"
                );
                Timer::after_millis(200).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Dormant);
            })
            .await;
        });
    }

    #[cfg(all(feature = "split", feature = "_ble"))]
    #[test]
    fn peripheral_goes_off_with_the_central_and_only_a_local_key_ends_it() {
        use crate::event::{Axis, AxisEvent, AxisValType, CentralConnectedEvent, KeyboardEvent, PointingEvent};

        block_on(async {
            select(run_peripheral_sleep_manager(), async {
                publish_event(CentralConnectedEvent { connected: true });
                Timer::after_millis(10).await;
                follow_central(SleepState::Off);
                Timer::after_millis(10).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Off);
                follow_central(SleepState::Active);
                publish_event(PointingEvent {
                    device_id: 0,
                    axes: [Axis::X, Axis::Y, Axis::Z].map(|axis| AxisEvent {
                        typ: AxisValType::Rel,
                        axis,
                        value: 4,
                    }),
                });
                Timer::after_secs(10).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Off,
                    "only a local key ends Off"
                );

                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Active);
                Timer::after_secs(6).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Dormant,
                    "unlinked: the central's states from before Off are gone"
                );
            })
            .await;
        });
    }
}
