//! Keyboard sleep state.
//!
//! Each node has one writer of its [`SleepState`]: its sleep manager, or the
//! node it follows. Modules read the state with
//! [`current_sleep_state`](crate::state::current_sleep_state) or subscribe to
//! `SleepStateEvent`; most only ask [`SleepState::is_sleeping`].
//!
//! A unibody keyboard or split central runs [`run_sleep_manager`], which derives
//! the state from the time since the last activity and whether a host listens.
//! A BLE split peripheral runs [`run_peripheral_sleep_manager`]: while linked it
//! takes the central's last state, unlinked it derives its own. A serial
//! peripheral is always linked and takes the central's state directly, and a
//! dongle takes its keyboard's.

use core::cell::Cell;

#[cfg(all(feature = "split", feature = "_ble"))]
use embassy_futures::select::select;
use embassy_futures::select::select3;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
#[cfg(all(feature = "split", feature = "_ble"))]
use futures::{FutureExt, select_biased};
use rmk_types::connection::{ConnectionType, UsbState};

#[cfg(all(feature = "split", feature = "_ble"))]
use crate::event::{CentralConnectedEvent, KeyboardEvent, PointingEvent};
use crate::event::{ConnectionStatusChangeEvent, EventSubscriber, SleepState, SubscribableEvent};
use crate::state::{current_connection_status, set_sleep_state};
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
/// Makes the manager derive the state again.
static WAKE_MANAGER: Signal<RawMutex, ()> = Signal::new();
/// The state the central last sent over the split link.
#[cfg(all(feature = "split", feature = "_ble"))]
static CENTRAL_STATE: Signal<RawMutex, SleepState> = Signal::new();

// `system_off` wakes the chip only through armed matrix pins, and a display
// panel stays on through it.
const _: () = core::assert!(
    !crate::SYSTEM_OFF_ENABLED || OFF_AFTER.is_some(),
    "keyboard.toml: [rmk] system_off requires off_timeout_seconds > 0"
);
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
            None => false,
            Some(ConnectionType::Usb) => status.usb != UsbState::Suspended,
            Some(ConnectionType::Ble) => !status.selected_profile().host_suspended,
        };
        let usb_unplugged = status.usb == UsbState::Disabled;
        let last_activity = LAST_ACTIVITY.lock(Cell::get);
        let paused = Instant::now().saturating_duration_since(last_activity);
        let (state, next_change) = derive(paused, host_listening, usb_unplugged, SLEEP_AFTER, OFF_AFTER);
        set_sleep_state(state);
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
                select3(WAKE_MANAGER.wait(), connection_events.next_event(), timer).await;
            }
        }
    }
}

/// The sleep manager of a BLE split peripheral, started by `run_rmk_split_peripheral`.
#[cfg(all(feature = "split", feature = "_ble"))]
pub(crate) async fn run_peripheral_sleep_manager() -> ! {
    let mut keys = KeyboardEvent::subscriber();
    let mut pointing = PointingEvent::subscriber();
    let mut link = CentralConnectedEvent::subscriber();
    // Local activity on this half; used only while unlinked.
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
        set_sleep_state(state);
        if state.is_off() {
            // The radio goes down, so nothing but a local key can end Off. Not
            // pointing: an analog joystick reports even while centered.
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
            _ = pointing.next_event().fuse() => last_activity = Instant::now(),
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

/// Take the keyboard's sleep state, received by its dongle.
#[cfg(feature = "dongle")]
pub(crate) fn follow_keyboard(state: SleepState) {
    set_sleep_state(state);
}

/// Take the central's sleep state, received over the split link.
#[cfg(feature = "split")]
pub(crate) fn follow_central(state: SleepState) {
    #[cfg(feature = "_ble")]
    CENTRAL_STATE.signal(state);
    // A serial peripheral is always linked and runs no manager.
    #[cfg(not(feature = "_ble"))]
    set_sleep_state(state);
}

#[cfg(test)]
mod tests {
    use embassy_futures::select::select;

    use super::*;
    use crate::event::publish_event;
    use crate::state::current_sleep_state;
    use crate::test_support::test_block_on as block_on;

    /// Test builds have no host and no sleep timeout, so a paused keyboard is Dormant.
    fn sleeping() -> bool {
        current_sleep_state() == SleepState::Dormant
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
                assert_eq!(current_sleep_state(), SleepState::Idle);

                set_usb_state(UsbState::Suspended);
                Timer::after_millis(10).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Dormant,
                    "a host change is not activity"
                );

                set_preferred_connection(ConnectionType::Ble);
                set_ble_state(0, BleState::Connected);
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Idle);
                set_ble_host_suspended(0, true);
                Timer::after_millis(10).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Dormant,
                    "a suspended host does not listen"
                );
                set_ble_host_suspended(0, false);
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Idle);

                report_activity();
                Timer::after_millis(1).await;
                assert_eq!(current_sleep_state(), SleepState::Active);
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
                    current_sleep_state(),
                    SleepState::Active,
                    "key activity must wake the keyboard"
                );
            })
            .await;
        });
    }

    /// Ball motion is activity too. A trackball can go minutes without a key
    /// event, and treating only `KeyboardEvent` as activity put a board that is
    /// being actively moused to sleep mid-use.
    #[test]
    fn pointing_activity_restarts_the_idle_timeout() {
        use embassy_futures::select::select3;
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
        use embassy_futures::select::select3;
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
        use crate::event::{CentralConnectedEvent, KeyboardEvent};

        block_on(async {
            select(run_peripheral_sleep_manager(), async {
                Timer::after_secs(6).await;
                assert_eq!(current_sleep_state(), SleepState::Dormant, "unlinked, nobody listens");
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Active, "unlinked, local keys count");

                publish_event(CentralConnectedEvent { connected: true });
                follow_central(SleepState::Sleep);
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Sleep);
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_secs(10).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Sleep,
                    "linked, only the central decides"
                );

                publish_event(CentralConnectedEvent { connected: false });
                Timer::after_millis(4900).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Active,
                    "the unlink restarts the clock"
                );
                Timer::after_millis(200).await;
                assert_eq!(current_sleep_state(), SleepState::Dormant);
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
                assert_eq!(current_sleep_state(), SleepState::Off);
                follow_central(SleepState::Active);
                // A centered joystick sample.
                publish_event(PointingEvent {
                    device_id: 0,
                    axes: [Axis::X, Axis::Y, Axis::Z].map(|axis| AxisEvent {
                        typ: AxisValType::Rel,
                        axis,
                        value: 0,
                    }),
                });
                Timer::after_secs(10).await;
                assert_eq!(current_sleep_state(), SleepState::Off, "only a local key ends Off");

                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Active);
                Timer::after_secs(6).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Dormant,
                    "unlinked: the central's states from before Off are gone"
                );
            })
            .await;
        });
    }
}
