//! Keyboard sleep state.
//!
//! One manager per node owns the [`SleepState`] and is its only writer. It
//! derives the state from two inputs: the time since the last activity, and
//! whether a host is listening. Every change is published as one
//! [`SleepStateEvent`]. Modules map the state to their own behavior and keep
//! their own timers, such as the advertising timeout.
//!
//! A unibody keyboard or split central runs [`run_sleep_manager`]. A split
//! peripheral takes the central's state with [`follow_central`]; a BLE one also
//! runs [`run_peripheral_sleep_manager`] for when its link drops. A dongle
//! republishes the keyboard's event.

use core::cell::Cell;

use embassy_futures::select::select3;
#[cfg(all(feature = "split", feature = "_ble"))]
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::Mutex;
#[cfg(all(feature = "split", feature = "_ble"))]
use embassy_sync::signal::Signal;
use embassy_sync::watch::Watch;
use embassy_time::{Duration, Instant, Timer};
use rmk_types::connection::{ConnectionType, UsbState};

#[cfg(all(feature = "split", feature = "_ble"))]
use crate::event::{CentralConnectedEvent, KeyboardEvent, PointingEvent};
use crate::event::{ConnectionStatusChangeEvent, EventSubscriber, SleepStateEvent, SubscribableEvent, publish_event};
use crate::{RawMutex, SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS};

/// Time without activity after which the user counts as paused.
const IDLE_AFTER: Duration = Duration::from_secs(5);

/// How much power the keyboard may save right now, from most to least
/// responsive. A split central sends it to its peripherals and a keyboard to
/// its dongle.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, postcard::experimental::max_size::MaxSize,
)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SleepState {
    /// The user is typing: every event needs minimal latency.
    Active,
    /// The user paused, and a host is listening.
    Idle,
    /// The user is gone past the sleep timeout, and a host is listening.
    Sleep,
    /// The user paused, and no host is listening: none is connected, or it is
    /// suspended.
    Dormant,
}

impl SleepState {
    /// Sleep or Dormant: the keyboard sleeps.
    pub fn is_asleep(&self) -> bool {
        matches!(self, Self::Sleep | Self::Dormant)
    }
}

static SLEEP_STATE: Mutex<RawMutex, Cell<SleepState>> = Mutex::new(Cell::new(SleepState::Active));

/// The current sleep state.
///
/// Subscribe to [`SleepStateEvent`] before reading this, or a change landing in
/// between is lost.
pub fn current_sleep_state() -> SleepState {
    SLEEP_STATE.lock(|s| s.get())
}

/// Set the sleep state, and publish it if it changed. Only the node's sleep
/// manager or follower calls this.
fn update(next: SleepState) {
    let changed = SLEEP_STATE.lock(|cell| cell.replace(next) != next);
    if changed {
        debug!("Sleep state: {:?}", next);
        publish_event(SleepStateEvent::new(next));
    }
}

/// The instant of the last activity. Written on every activity, read by the
/// manager.
static ACTIVITY: Watch<RawMutex, Instant, 1> = Watch::new();

/// Report keyboard activity: wake the keyboard up, or restart the idle timers.
pub fn report_activity() {
    ACTIVITY.sender().send(Instant::now());
}

/// Wait until the state is Active, or return at once if it already is. Used
/// after an advertising timeout to start advertising again.
pub(crate) async fn wait_for_typing() {
    // Subscribed before the current state is read, so no change is lost.
    let mut events = SleepStateEvent::subscriber();
    if current_sleep_state() == SleepState::Active {
        return;
    }
    while events.next_event().await.0 != SleepState::Active {}
}

/// Take the central's sleep state, received over the split link.
#[cfg(feature = "split")]
pub(crate) fn follow_central(state: SleepState) {
    #[cfg(feature = "_ble")]
    CENTRAL.signal(state);
    // A serial peripheral is always linked and runs no manager, so this is the
    // only writer of its sleep state.
    #[cfg(not(feature = "_ble"))]
    update(state);
}

/// The central's latest sleep state, for the BLE peripheral's manager.
#[cfg(all(feature = "split", feature = "_ble"))]
static CENTRAL: Signal<RawMutex, SleepState> = Signal::new();

/// The sleep manager of a unibody keyboard or split central, started by
/// `Keyboard::run`.
pub(crate) async fn run_sleep_manager() -> ! {
    // `split_central_sleep_timeout_seconds`; 0 disables the sleep timeout.
    let sleep_timeout = match SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS {
        0 => {
            info!("Sleep manager started, sleep timeout disabled (timeout = 0)");
            None
        }
        secs => {
            info!("Sleep manager started with {}s sleep timeout", secs);
            Some(Duration::from_secs(secs.into()))
        }
    };
    // A sleep timeout under IDLE_AFTER goes from Active straight to Sleep.
    let idle = sleep_timeout.map_or(IDLE_AFTER, |t| IDLE_AFTER.min(t));
    let mut activity = ACTIVITY.receiver().expect("one sleep manager per node");
    // Subscribed before the first read of the connection status below, so no
    // change is lost. A lagging subscriber only skips to the newest event, and
    // the loop re-reads the full status anyway.
    let mut connection_events = ConnectionStatusChangeEvent::subscriber();
    // The start counts as activity.
    report_activity();
    loop {
        let now = Instant::now();
        let last_activity = activity.try_get().unwrap_or(now);
        // Only the active link counts. On BLE, the selected profile's host is
        // suspended after HID suspend.
        let status = crate::state::current_connection_status();
        let host_listening = match status.decide_active() {
            None => false,
            Some(ConnectionType::Usb) => status.usb != UsbState::Suspended,
            Some(ConnectionType::Ble) => !status.selected_profile().host_suspended,
        };
        let elapsed = now.saturating_duration_since(last_activity);
        update(if elapsed < idle {
            SleepState::Active
        } else if !host_listening {
            // Without a listening host, nothing needs a fast response.
            SleepState::Dormant
        } else if sleep_timeout.is_some_and(|t| elapsed >= t) {
            SleepState::Sleep
        } else {
            SleepState::Idle
        });
        // Wake at the next threshold the elapsed time crosses. Every wake-up
        // re-reads all inputs above, so which one fired doesn't matter.
        // Activity carries its own instant, so a timer racing it can't cause a
        // spurious transition. `Instant::MAX` never fires.
        let next = [Some(idle), sleep_timeout]
            .into_iter()
            .flatten()
            .find(|t| *t > elapsed)
            .map_or(Instant::MAX, |t| last_activity + t);
        select3(activity.changed(), connection_events.next_event(), Timer::at(next)).await;
    }
}

#[cfg(all(feature = "split", feature = "_ble"))]
/// The sleep manager of a BLE split peripheral, started by
/// `run_rmk_split_peripheral`. While linked it
/// takes the central's state from [`follow_central`]. Unlike a serial
/// peripheral it can lose its link, so it then derives the state from this
/// half's own key and pointing events.
pub(crate) async fn run_peripheral_sleep_manager() -> ! {
    let mut link = CentralConnectedEvent::subscriber();
    let mut active_until = Instant::now() + IDLE_AFTER;
    loop {
        // A state that arrived before the link dropped is stale. One that
        // arrives while unlinked belongs to the next link, so it is kept.
        CENTRAL.reset();

        // Unlinked: no host listens, so the state is Active for IDLE_AFTER
        // after the last input, then Dormant. Count this half's own key and
        // pointing events, since it doesn't run `Keyboard`. An unread
        // subscriber would stall publishers.
        let manage_locally = async {
            let mut keys = KeyboardEvent::subscriber();
            let mut pointing = PointingEvent::subscriber();
            loop {
                let active = Instant::now() < active_until;
                update(if active {
                    SleepState::Active
                } else {
                    SleepState::Dormant
                });
                let input = select(keys.next_event(), pointing.next_event());
                let idle = Timer::at(if active { active_until } else { Instant::MAX });
                if let Either::First(_) = select(input, idle).await {
                    active_until = Instant::now() + IDLE_AFTER;
                }
            }
        };
        select(manage_locally, async { while !link.next_event().await.connected {} }).await;

        // Linked: apply the central's state as it arrives.
        let follow = async {
            loop {
                update(CENTRAL.wait().await);
            }
        };
        select(follow, async { while link.next_event().await.connected {} }).await;

        // Unlinked, a pause is Dormant, so only a typing user keeps the
        // peripheral Active, for IDLE_AFTER. Losing the link isn't activity.
        active_until = match current_sleep_state() {
            SleepState::Active => Instant::now() + IDLE_AFTER,
            _ => Instant::now(),
        };
    }
}

#[cfg(test)]
mod tests {
    use embassy_futures::select::select;

    use super::*;
    use crate::test_support::test_block_on as block_on;

    /// Run the manager until `script` finishes. Test builds have a sleep
    /// timeout of 0, so without a host the state is Dormant 5 s after the last
    /// activity.
    fn with_sleep_manager(script: impl core::future::Future<Output = ()>) {
        block_on(async {
            select(run_sleep_manager(), script).await;
        });
    }

    fn sleeping() -> bool {
        current_sleep_state().is_asleep()
    }

    #[test]
    fn keyboard_runs_configured_sleep_manager() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::core_traits::Runnable;
        use crate::keyboard::Keyboard;
        use crate::keymap::{KeyMap, KeymapData};

        block_on(async {
            let mut behavior = BehaviorConfig::default();
            let positional: PositionalConfig<1, 1> = PositionalConfig::default();
            let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);

            select(keyboard.run(), async {
                // Past the 5 s idle threshold. No host is connected.
                Timer::after_secs(6).await;
                assert_eq!(current_sleep_state(), SleepState::Dormant);
                report_activity();
                Timer::after_millis(1).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Active,
                    "the keyboard's sleep manager must process activity"
                );
            })
            .await;
        });
    }

    #[test]
    fn a_listening_host_keeps_a_paused_keyboard_idle() {
        assert_eq!(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS, 0);
        with_sleep_manager(async {
            crate::state::set_usb_state(UsbState::Configured);
            Timer::after_secs(4).await;
            assert_eq!(current_sleep_state(), SleepState::Active);
            Timer::after_secs(2).await;
            assert_eq!(current_sleep_state(), SleepState::Idle);
            Timer::after_secs(30).await;
            assert_eq!(current_sleep_state(), SleepState::Idle, "no sleep timer with timeout 0");
        });
    }

    #[test]
    fn sleeps_without_a_host_and_wakes_on_activity() {
        with_sleep_manager(async {
            let mut events = SleepStateEvent::subscriber();
            Timer::after_millis(4900).await;
            assert!(!sleeping(), "still inside the idle threshold");

            Timer::after_millis(200).await;
            assert_eq!(events.next_event().await.0, SleepState::Dormant);

            report_activity();
            Timer::after_millis(10).await;
            assert_eq!(
                events.next_event().await.0,
                SleepState::Active,
                "activity wakes the keyboard"
            );
        });
    }

    /// #1390: a host that connects or disconnects while the keyboard is paused
    /// changes the state, so the split link can re-apply its parameters.
    #[test]
    fn host_change_while_paused_changes_the_state() {
        with_sleep_manager(async {
            Timer::after_secs(6).await;
            assert_eq!(current_sleep_state(), SleepState::Dormant);

            let mut events = SleepStateEvent::subscriber();
            crate::state::set_usb_state(UsbState::Configured);
            assert_eq!(
                events.next_event().await.0,
                SleepState::Idle,
                "a link change is not activity"
            );

            crate::state::set_usb_state(UsbState::Disabled);
            assert_eq!(events.next_event().await.0, SleepState::Dormant);
        });
    }

    #[test]
    fn suspended_usb_host_is_dormant_once_the_user_pauses() {
        with_sleep_manager(async {
            crate::state::set_usb_state(UsbState::Suspended);
            Timer::after_millis(10).await;
            assert_eq!(current_sleep_state(), SleepState::Active, "typing wakes the host");
            Timer::after_secs(5).await;
            assert_eq!(current_sleep_state(), SleepState::Dormant);
        });
    }

    #[test]
    fn keyboard_activity_restarts_timeout_and_wakes_from_sleep() {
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

            let script = async {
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
                assert!(!sleeping(), "key activity must wake the keyboard");
            };

            // `run` also starts the sleep manager.
            select(keyboard.run(), script).await;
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

    /// After an advertising timeout, BLE waits until the user types.
    #[test]
    fn wait_for_typing_ends_when_the_user_types() {
        use embassy_futures::select::Either;

        with_sleep_manager(async {
            report_activity();
            Timer::after_millis(10).await;
            let waited = select(wait_for_typing(), Timer::after_millis(100)).await;
            assert!(matches!(waited, Either::First(())), "a typing user ends it at once");

            Timer::after_secs(6).await;
            assert!(sleeping());
            let waited = select(wait_for_typing(), Timer::after_secs(5)).await;
            assert!(matches!(waited, Either::Second(())), "no activity: it keeps waiting");

            let waited = select(wait_for_typing(), async {
                Timer::after_millis(10).await;
                report_activity();
                Timer::after_secs(1).await;
            })
            .await;
            assert!(matches!(waited, Either::First(())), "activity ends it");
        });
    }

    /// A serial split peripheral takes the central's state.
    #[cfg(all(feature = "split", not(feature = "_ble")))]
    #[test]
    fn serial_peripheral_takes_the_central_state() {
        follow_central(SleepState::Sleep);
        assert_eq!(current_sleep_state(), SleepState::Sleep);
    }

    #[test]
    fn ble_host_suspend_makes_a_paused_keyboard_dormant() {
        use rmk_types::ble::BleState;

        assert_eq!(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS, 0);
        block_on(async {
            select(run_sleep_manager(), async {
                crate::state::set_ble_state(0, BleState::Connected);
                Timer::after_secs(6).await;
                assert_eq!(current_sleep_state(), SleepState::Idle);

                crate::state::set_ble_host_suspended(0, true);
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Dormant);

                crate::state::set_ble_host_suspended(0, false);
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Idle);

                crate::state::set_ble_host_suspended(0, true);
                crate::state::set_ble_state(0, BleState::Inactive);
                crate::state::set_ble_state(0, BleState::Connected);
                Timer::after_millis(10).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Idle,
                    "a reconnect starts with the host awake"
                );
            })
            .await;
        });
    }

    #[cfg(all(feature = "split", feature = "_ble"))]
    #[test]
    fn peripheral_follows_the_central_while_linked() {
        use embassy_futures::select::select;

        use crate::event::{CentralConnectedEvent, KeyboardEvent};

        let central = follow_central;
        block_on(async {
            select(run_peripheral_sleep_manager(), async {
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Active);

                publish_event(CentralConnectedEvent { connected: true });
                central(SleepState::Active);
                Timer::after_secs(6).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Active,
                    "the central's state, not the local timer"
                );

                central(SleepState::Sleep);
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Sleep);

                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Sleep,
                    "local keys don't override the central while linked"
                );

                publish_event(CentralConnectedEvent { connected: false });
                Timer::after_millis(10).await;
                assert_eq!(
                    current_sleep_state(),
                    SleepState::Dormant,
                    "unlinked, a paused user is Dormant at once"
                );

                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Active, "unlinked: local keys");

                // Losing the link while the central's user types keeps the
                // peripheral Active for the idle threshold.
                publish_event(CentralConnectedEvent { connected: true });
                central(SleepState::Active);
                Timer::after_secs(6).await;
                publish_event(CentralConnectedEvent { connected: false });
                Timer::after_millis(4500).await;
                assert_eq!(current_sleep_state(), SleepState::Active);
                Timer::after_millis(600).await;
                assert_eq!(current_sleep_state(), SleepState::Dormant);
            })
            .await;
        });
    }

    /// The peripheral counts its own key and pointing events as activity.
    #[cfg(all(feature = "split", feature = "_ble"))]
    #[test]
    fn peripheral_reports_local_key_activity() {
        use embassy_futures::select::select;

        use crate::event::KeyboardEvent;

        block_on(async {
            select(run_peripheral_sleep_manager(), async {
                Timer::after_secs(10).await;
                assert_eq!(current_sleep_state(), SleepState::Dormant);
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(current_sleep_state(), SleepState::Active);
            })
            .await;
        });
    }
}
