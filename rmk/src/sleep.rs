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

use embassy_futures::select::select;
#[cfg(all(feature = "split", feature = "_ble"))]
use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use rmk_types::connection::UsbState;
use rmk_types::sleep::SleepState;
#[cfg(feature = "_ble")]
use rmk_types::{ble::BleState, connection::ConnectionType};

#[cfg(all(feature = "split", feature = "_ble"))]
use crate::event::KeyboardEvent;
#[cfg(feature = "_ble")]
use crate::event::{EventSubscriber, SubscribableEvent};
use crate::event::{SleepStateEvent, publish_event};
#[cfg(not(feature = "_ble"))]
use crate::state::current_usb_state;
#[cfg(feature = "_ble")]
use crate::state::{ble_host_suspended, current_connection_status};
use crate::{RawMutex, SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS};

/// Time without activity after which the user counts as paused.
const IDLE_AFTER: Duration = Duration::from_secs(5);

/// Time without activity after which a listening host's keyboard sleeps; set
/// in `keyboard.toml`, where 0 turns it off.
const SLEEP_AFTER: Option<Duration> = match SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS {
    0 => None,
    secs => Some(Duration::from_secs(secs as u64)),
};

/// When the user last typed or moved a pointer on a unibody keyboard or split central.
static LAST_ACTIVITY: Mutex<RawMutex, Cell<Instant>> = Mutex::new(Cell::new(Instant::from_ticks(0)));
/// Makes the manager derive the state again. Everything the manager reads has
/// to signal this when it changes.
static WAKE_MANAGER: Signal<RawMutex, ()> = Signal::new();
/// The state the central last sent over the split link, `None` once the link
/// ends. One signal for both, so an unread state can't outlive its link.
#[cfg(all(feature = "split", feature = "_ble"))]
static CENTRAL_STATE: Signal<RawMutex, Option<SleepState>> = Signal::new();

/// Report keyboard activity: wake the keyboard up and restart the timeouts.
///
/// Call it for key events and for pointer motion that is left after filtering,
/// not for raw samples: a resting analog joystick sends one on every scan.
pub fn report_activity() {
    LAST_ACTIVITY.lock(|last| last.set(Instant::now()));
    WAKE_MANAGER.signal(());
}

/// Report that a host may have started or stopped listening.
pub(crate) fn host_changed() {
    WAKE_MANAGER.signal(());
}

/// The state after `paused` without activity, and the pause at which it next
/// changes without new input.
fn derive(paused: Duration, host_listening: bool, sleep_after: Option<Duration>) -> (SleepState, Option<Duration>) {
    // A sleep timeout below `IDLE_AFTER` goes straight from Active to Sleep.
    let idle_after = sleep_after.map_or(IDLE_AFTER, |t| t.min(IDLE_AFTER));
    if paused < idle_after {
        (SleepState::Active, Some(idle_after))
    } else if !host_listening {
        // Without a listening host, nothing needs a fast response.
        (SleepState::Dormant, None)
    } else {
        match sleep_after {
            Some(t) if paused >= t => (SleepState::Sleep, None),
            next => (SleepState::Idle, next),
        }
    }
}

/// The sleep manager of a unibody keyboard or split central, started by
/// `Keyboard::run`.
pub(crate) async fn run_sleep_manager() -> ! {
    // The start counts as activity.
    report_activity();
    loop {
        // Before the reads below, so a change during them wakes the manager again.
        WAKE_MANAGER.reset();
        #[cfg(feature = "_ble")]
        let host_listening = {
            let status = current_connection_status();
            // A host being advertised to may connect any moment, even while a
            // suspended USB host is the active one.
            status.selected_profile().state == BleState::Advertising
                || match status.decide_active() {
                    None => false,
                    Some(ConnectionType::Usb) => status.usb != UsbState::Suspended,
                    Some(ConnectionType::Ble) => !ble_host_suspended(status.selected),
                }
        };
        #[cfg(not(feature = "_ble"))]
        let host_listening = current_usb_state() == UsbState::Configured;
        let last_activity = LAST_ACTIVITY.lock(|last| last.get());
        let paused = Instant::now().saturating_duration_since(last_activity);
        let (state, next_change) = derive(paused, host_listening, SLEEP_AFTER);
        publish_event(SleepStateEvent(state));
        let timer = Timer::at(next_change.map_or(Instant::MAX, |t| last_activity + t));
        if state == SleepState::Active {
            // Nothing but time ends Active: activity only moves the deadline,
            // which is read again once the timer fires.
            timer.await;
        } else {
            select(WAKE_MANAGER.wait(), timer).await;
        }
    }
}

/// The sleep manager of a BLE split peripheral, started by `run_rmk_split_peripheral`.
/// Unlinked, it counts only its own key presses: pointing activity is filtered
/// and reported by the central's processors, which this half doesn't run.
#[cfg(all(feature = "split", feature = "_ble"))]
pub(crate) async fn run_peripheral_sleep_manager() -> ! {
    let mut keys = KeyboardEvent::subscriber();
    // Local key activity on this half; used only while unlinked.
    let mut last_activity = Instant::now();
    // The central's state, once it has sent one on this link.
    let mut linked: Option<SleepState> = None;
    loop {
        let (state, next_change) = match linked {
            Some(state) => (state, None),
            // Unlinked, no host listens.
            None => derive(
                Instant::now().saturating_duration_since(last_activity),
                false,
                SLEEP_AFTER,
            ),
        };
        publish_event(SleepStateEvent(state));
        let timer = Timer::at(next_change.map_or(Instant::MAX, |t| last_activity + t));
        match select3(CENTRAL_STATE.wait(), keys.next_event(), timer).await {
            Either3::First(state) => {
                // The user may have been typing on the central, which this half
                // can't see, so count from the unlink.
                if state.is_none() && linked == Some(SleepState::Active) {
                    last_activity = Instant::now();
                }
                linked = state;
            }
            Either3::Second(_) => last_activity = Instant::now(),
            Either3::Third(()) => {}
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
    CENTRAL_STATE.signal(Some(state));
    // A serial peripheral is always linked and runs no manager.
    #[cfg(not(feature = "_ble"))]
    publish_event(SleepStateEvent(state));
}

/// Stop following the central, whose link ended.
#[cfg(all(feature = "split", feature = "_ble"))]
pub(crate) fn unfollow_central() {
    CENTRAL_STATE.signal(None);
}

#[cfg(test)]
mod tests {
    use embassy_futures::select::select3;

    use super::*;
    use crate::event::StateEvent;
    use crate::test_support::test_block_on as block_on;

    /// Test builds have no host and no sleep timeout, so a paused keyboard is Dormant.
    fn sleeping() -> bool {
        SleepStateEvent::current().0 == SleepState::Dormant
    }

    #[test]
    fn state_and_next_change_follow_the_pause_the_host_and_the_timeout() {
        use SleepState::*;

        let secs = Duration::from_secs;
        // (paused, host listening, sleep timeout) -> (state, next change)
        let cases = [
            ((4, true, Some(20)), (Active, Some(5))),
            ((5, true, Some(20)), (Idle, Some(20))),
            ((20, true, Some(20)), (Sleep, None)),
            ((5, false, Some(20)), (Dormant, None)),
            ((1000, true, None), (Idle, None)),
            // A timeout below the idle time skips Idle.
            ((2, true, Some(3)), (Active, Some(3))),
            ((3, true, Some(3)), (Sleep, None)),
        ];
        for ((paused, host, sleep), (state, next)) in cases {
            assert_eq!(
                derive(secs(paused), host, sleep.map(secs)),
                (state, next.map(secs)),
                "{paused}s {host} {sleep:?}"
            );
        }
    }

    /// The manager moves on by itself, on host changes, and on activity.
    #[test]
    fn manager_reacts_to_time_host_changes_and_activity() {
        use crate::state::set_usb_state;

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

                report_activity();
                Timer::after_millis(1).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Active);
            })
            .await;
        });
    }

    /// Every host input, and every change from one to another, while the user is paused.
    #[cfg(feature = "_ble")]
    #[test]
    fn a_paused_keyboard_is_dormant_only_when_no_host_listens() {
        use rmk_types::ble::BleState::{Advertising, Connected, Inactive};
        use rmk_types::connection::ConnectionType::{Ble, Usb};
        use rmk_types::connection::UsbState::{Configured, Disabled, Enabled, Suspended};

        use crate::state::{set_ble_host_suspended, set_ble_state, set_preferred_connection, set_usb_state};

        let mut inputs = std::vec::Vec::new();
        for usb in [Disabled, Enabled, Configured, Suspended] {
            for ble in [
                (Inactive, false),
                (Advertising, false),
                (Connected, false),
                (Connected, true),
            ] {
                for preferred in [Usb, Ble] {
                    let listening = match (usb, ble, preferred) {
                        (_, (Advertising, _), _) => true,
                        (Configured, (Inactive, _), _) => true,
                        (Configured, (Connected, _), Usb) => true,
                        (Suspended, (Connected, _), Usb) => false,
                        (_, (Connected, suspended), _) => !suspended,
                        _ => false,
                    };
                    inputs.push((usb, ble, preferred, listening));
                }
            }
        }

        block_on(async {
            select(run_sleep_manager(), async {
                Timer::after_secs(6).await;
                let mut now = (Disabled, (Inactive, false), Usb);
                for from in &inputs {
                    for to in &inputs {
                        for &(usb, ble, preferred, listening) in [from, to] {
                            // Like the stacks, only write what changes.
                            if now.0 != usb {
                                set_usb_state(usb);
                            }
                            if now.2 != preferred {
                                set_preferred_connection(preferred);
                            }
                            if now.1.0 != ble.0 {
                                set_ble_state(0, ble.0);
                            }
                            set_ble_host_suspended(0, ble.1);
                            Timer::after_micros(100).await;
                            let expected = if listening {
                                SleepState::Idle
                            } else {
                                SleepState::Dormant
                            };
                            assert_eq!(
                                SleepStateEvent::current().0,
                                expected,
                                "{now:?} -> {usb:?} {ble:?} {preferred:?}"
                            );
                            now = (usb, ble, preferred);
                        }
                    }
                }
            })
            .await;
        });
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn a_link_that_encrypts_again_ends_the_hosts_suspend() {
        use rmk_types::ble::BleState;

        use crate::state::{set_ble_host_suspended, set_ble_state};

        block_on(async {
            select(run_sleep_manager(), async {
                set_ble_state(0, BleState::Connected);
                set_ble_host_suspended(0, true);
                Timer::after_secs(6).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Dormant);
                set_ble_state(0, BleState::Connected);
                Timer::after_millis(1).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Idle);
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
        use crate::event::{Axis, AxisEvent, AxisValType, PointingEvent};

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

                unfollow_central();
                Timer::after_millis(1).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Dormant,
                    "losing a sleeping central is no activity"
                );

                follow_central(SleepState::Active);
                Timer::after_secs(10).await;
                unfollow_central();
                Timer::after_millis(4900).await;
                assert_eq!(
                    SleepStateEvent::current().0,
                    SleepState::Active,
                    "the user may have been typing on the central"
                );
                Timer::after_millis(200).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Dormant);
            })
            .await;
        });
    }

    #[cfg(all(feature = "split", feature = "_ble"))]
    #[test]
    fn a_state_the_peripheral_did_not_read_ends_with_its_link() {
        block_on(async {
            select(run_peripheral_sleep_manager(), async {
                Timer::after_secs(6).await;
                follow_central(SleepState::Active);
                unfollow_central();
                Timer::after_millis(1).await;
                assert_eq!(SleepStateEvent::current().0, SleepState::Dormant);
            })
            .await;
        });
    }
}
