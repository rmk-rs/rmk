//! Keyboard-wide sleep management.
//!
//! One manager owns the keyboard's sleep state: it watches [`SLEEP_INPUT`],
//! latches each decision in [`SLEEPING_STATE`] for pollers like the battery
//! service, and publishes it as [`SleepStateEvent`] for everything else — the
//! display, and on split centrals the per-link connection-parameter followers
//! in `split::ble::central`.

use core::sync::atomic::Ordering;

use embassy_futures::select::{Either, select};
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};

use crate::SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS;
use crate::event::{SleepStateEvent, publish_event};
use crate::state::SLEEPING_STATE;

/// Input to [`run_sleep_manager`], same encoding as [`SLEEPING_STATE`]:
/// - `true`: sleep now, without waiting out the idle timeout
/// - `false`: activity — wake up, or restart the idle timeout
static SLEEP_INPUT: Signal<crate::RawMutex, bool> = Signal::new();

/// Report keyboard activity: wake the keyboard up, or restart the idle timeout
/// when it's already awake.
pub fn report_activity() {
    #[cfg(feature = "_ble")]
    record_activity();
    SLEEP_INPUT.signal(false);
}

#[cfg(feature = "_ble")]
fn record_activity() {
    crate::state::LAST_ACTIVITY_TIMESTAMP
        .sender()
        .send(embassy_time::Instant::now().as_secs() as u32);
}

/// Ask the keyboard to sleep now instead of waiting out the idle timeout. Sent
/// when the host suspends us or when advertising times out.
pub fn request_sleep() {
    SLEEP_INPUT.signal(true);
}

/// The keyboard's one sleep manager.
///
/// Started by `Keyboard::run` on a unibody or split central. Split peripherals
/// follow the central's sleep events instead.
///
/// When `split_central_sleep_timeout_seconds` is 0 (the default), both automatic
/// sleep and explicit sleep requests are disabled.
pub(crate) async fn run_sleep_manager() {
    if SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS == 0 {
        info!("Sleep management disabled (timeout = 0)");
        core::future::pending::<()>().await;
        return;
    }

    info!(
        "Sleep manager started with {}s timeout",
        SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS
    );
    manage_sleep_state(Duration::from_secs(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS.into())).await
}

/// The sleep state machine, separate from [`run_sleep_manager`] only so tests
/// can drive it with a short timeout (the configured one is 0 in test builds).
async fn manage_sleep_state(idle_timeout: Duration) -> ! {
    loop {
        // Awake: sleep once the keyboard has been idle for `idle_timeout`, or as
        // soon as something asks us to. The input is polled first so activity
        // racing the timeout wins the tie instead of causing a spurious sleep.
        loop {
            match select(SLEEP_INPUT.wait(), Timer::after(idle_timeout)).await {
                Either::First(true) | Either::Second(_) => break,
                Either::First(false) => debug!("Activity detected, resetting sleep timeout"),
            }
        }
        info!("Entering sleep mode");
        SLEEPING_STATE.store(true, Ordering::Release);
        publish_event(SleepStateEvent::new(true));

        // Asleep: only activity wakes us; further sleep requests change nothing.
        while SLEEP_INPUT.wait().await {}

        info!("Waking up from sleep mode due to activity");
        SLEEPING_STATE.store(false, Ordering::Release);
        #[cfg(feature = "_ble")]
        record_activity();
        publish_event(SleepStateEvent::new(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_block_on as block_on;

    /// Run the state machine with a 1s idle timeout until `script` finishes.
    fn with_sleep_manager(script: impl core::future::Future<Output = ()>) {
        block_on(async {
            select(manage_sleep_state(Duration::from_secs(1)), script).await;
        });
    }

    fn sleeping() -> bool {
        crate::state::current_sleep_state()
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
                Timer::after_secs(u64::from(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS) + 1).await;
                assert_eq!(sleeping(), SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS != 0);
                report_activity();
                Timer::after_millis(1).await;
                assert!(!sleeping(), "the keyboard's sleep manager must process activity");
            })
            .await;
        });
    }

    #[test]
    fn zero_timeout_disables_idle_sleep_and_requests() {
        assert_eq!(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS, 0);
        block_on(async {
            select(run_sleep_manager(), async {
                request_sleep();
                Timer::after_secs(2).await;
                assert!(!sleeping());
                report_activity();
                Timer::after_secs(2).await;
                assert!(!sleeping());
            })
            .await;
        });
    }

    #[test]
    fn sleeps_when_idle_and_wakes_on_activity() {
        use crate::event::{EventSubscriber, SubscribableEvent};

        with_sleep_manager(async {
            let mut events = SleepStateEvent::subscriber();
            Timer::after_millis(900).await;
            assert!(!sleeping(), "still inside the idle timeout");

            Timer::after_millis(200).await;
            assert!(sleeping(), "idle timeout elapsed");
            assert_eq!(events.next_event().await, SleepStateEvent::new(true));

            report_activity();
            Timer::after_millis(10).await;
            assert!(!sleeping(), "activity wakes the keyboard");
            assert_eq!(events.next_event().await, SleepStateEvent::new(false));
        });
    }

    #[test]
    fn keyboard_activity_restarts_timeout_and_wakes_from_sleep() {
        use embassy_futures::select::select3;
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
                    Timer::after_millis(600).await;
                    assert!(!sleeping(), "key activity must restart the idle timeout");
                    publish_event(KeyboardEvent::key(0, 0, pressed));
                    Timer::after_millis(1).await;
                }
                Timer::after_millis(1100).await;
                assert!(sleeping());
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(1).await;
                assert!(!sleeping(), "key activity must wake the keyboard");
            };

            select3(manage_sleep_state(Duration::from_secs(1)), keyboard.run(), script).await;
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
        use crate::event::{Axis, AxisEvent, AxisValType, PointingEvent, publish_event};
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
                // Same shape as `activity_restarts_the_idle_timeout`, with the
                // ball as the only input: 1.8s of steady rolling, no key ever.
                for _ in 0..3 {
                    Timer::after_millis(600).await;
                    assert!(!sleeping(), "ball motion must restart the idle timeout");
                    publish_event(roll());
                    // Let the processor pick the event up before the next check.
                    Timer::after_millis(1).await;
                }
            };

            select3(manage_sleep_state(Duration::from_secs(1)), processor.run(), script).await;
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
                    Timer::after_millis(600).await;
                    assert!(!sleeping(), "joystick motion must restart the idle timeout");
                    publish_event(sample(7, 200));
                    Timer::after_millis(1).await;
                }
                for _ in 0..3 {
                    Timer::after_millis(400).await;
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
            select3(manage_sleep_state(Duration::from_secs(1)), processor.run(), script).await;
        });
    }

    #[test]
    fn sleep_request_skips_the_idle_timeout() {
        with_sleep_manager(async {
            request_sleep();
            Timer::after_millis(10).await;
            assert!(sleeping(), "a sleep request doesn't wait for the timeout");

            request_sleep();
            Timer::after_millis(10).await;
            assert!(sleeping(), "a second request while asleep changes nothing");

            report_activity();
            Timer::after_millis(10).await;
            assert!(!sleeping());
        });
    }
}
