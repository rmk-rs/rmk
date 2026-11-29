//! Keyboard power state.
//!
//! One manager per node owns the [`PowerState`] and is its only writer. It
//! combines two inputs:
//!
//! - [`UserMode`]: what latency the user tolerates, derived from activity only.
//! - [`Uplink`]: what the node can deliver, derived from the active upstream link.
//!
//! and derives the [`Latency`] the report path should run at. Every change is
//! published as one [`PowerStateEvent`] snapshot, so a module never sees half
//! of an update. Modules map the snapshot to their own behavior instead of
//! interpreting raw link state or timers.
//!
//! A unibody keyboard or split central runs [`run_power_manager`]. A split
//! peripheral runs its own manager from the `peripheral` module instead.

use core::cell::Cell;

use embassy_futures::select::select3;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::watch::Watch;
use embassy_time::{Duration, Instant, Timer};
use rmk_types::connection::{ConnectionType, UsbState};

use crate::event::{ConnectionStatusChangeEvent, EventSubscriber, PowerStateEvent, SubscribableEvent, publish_event};
use crate::{RawMutex, SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS};

#[cfg(feature = "split")]
pub(crate) mod peripheral;

/// Time without activity after which the user counts as [`UserMode::Idle`].
const IDLE_AFTER: Duration = Duration::from_secs(5);

/// How much latency the user tolerates right now, derived from activity only.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, postcard::experimental::max_size::MaxSize,
)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum UserMode {
    /// The user is typing: every event needs minimal latency.
    Typing,
    /// The user stopped briefly and is still there.
    Idle,
    /// The user is gone for minutes: the first event may be slower. This is
    /// what "sleeping" meant before the power state existed.
    Away,
    /// The user is gone for hours: the first event may take seconds. Not
    /// derived yet.
    Absent,
}

impl UserMode {
    /// Away or further: the keyboard sleeps.
    pub fn is_away(&self) -> bool {
        matches!(self, Self::Away | Self::Absent)
    }
}

/// What this node can deliver to the next hop: the active host for a central or
/// unibody keyboard. A linked split peripheral takes the central's uplink.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, postcard::experimental::max_size::MaxSize,
)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Uplink {
    /// The link is up and the host is awake.
    Live,
    /// The link is up and the host is suspended.
    HostAsleep,
    /// There is no upstream link.
    Unlinked,
}

/// How slowly the report path may react, ordered from least to most delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Latency {
    /// High-frequency operation. Not derived yet.
    Fast,
    /// Normal operation.
    Standard,
    /// The first event may be slower.
    Relaxed,
    /// The first event may take seconds.
    Lazy,
    /// Nothing will be delivered. Not derived yet.
    Unbounded,
}

impl Latency {
    /// Hard-coded so that the split link keeps the parameter sets it had
    /// before: awake, asleep with a host, and asleep without one. A suspended
    /// host caps the latency anyway, so it relaxes the link even while typing.
    pub fn derive(user: UserMode, uplink: Uplink) -> Self {
        match (user, uplink) {
            (_, Uplink::HostAsleep) => Self::Relaxed,
            (UserMode::Typing | UserMode::Idle, Uplink::Live | Uplink::Unlinked) => Self::Standard,
            (UserMode::Away | UserMode::Absent, Uplink::Live) => Self::Relaxed,
            (UserMode::Away | UserMode::Absent, Uplink::Unlinked) => Self::Lazy,
        }
    }
}

/// The node's power state. Every change is published as [`PowerStateEvent`].
/// A split central sends it to its peripherals and a keyboard to its dongle.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, postcard::experimental::max_size::MaxSize,
)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PowerState {
    pub user: UserMode,
    pub uplink: Uplink,
}

impl PowerState {
    const fn initial() -> Self {
        Self {
            user: UserMode::Typing,
            uplink: Uplink::Unlinked,
        }
    }

    /// How slowly the report path may react, derived from the other two.
    pub fn latency(&self) -> Latency {
        Latency::derive(self.user, self.uplink)
    }
}

static POWER_STATE: Mutex<RawMutex, Cell<PowerState>> = Mutex::new(Cell::new(PowerState::initial()));

/// The current power state.
///
/// Subscribe to [`PowerStateEvent`] before reading this, or a change landing in
/// between is lost.
pub fn current_power_state() -> PowerState {
    POWER_STATE.lock(|s| s.get())
}

/// Set the power state, and publish it if it changed.
fn update(next: PowerState) {
    let changed = POWER_STATE.lock(|cell| cell.replace(next) != next);
    if changed {
        debug!("Power state: {:?}", next);
        publish_event(PowerStateEvent::new(next));
    }
}

/// The instant of the last activity. Written on every activity, read by the
/// manager.
static ACTIVITY: Watch<RawMutex, Instant, 1> = Watch::new();

/// Report keyboard activity: wake the keyboard up, or restart the idle timers.
pub fn report_activity() {
    ACTIVITY.sender().send(Instant::now());
}

/// Wait until the user is typing, or return at once if they already are. Used
/// after an advertising timeout to start advertising again.
pub(crate) async fn wait_for_typing() {
    // Subscribed before the current state is read, so no change is lost.
    let mut events = PowerStateEvent::subscriber();
    if current_power_state().user == UserMode::Typing {
        return;
    }
    while events.next_event().await.user != UserMode::Typing {}
}

/// Dongle only: take the keyboard's user mode. The dongle has no manager, so
/// this is the only writer of its power state. The keyboard's uplink is its
/// link to the dongle, not the dongle's own host, so it isn't taken.
#[cfg(feature = "dongle")]
pub(crate) fn mirror_keyboard(state: PowerState) {
    update(PowerState {
        user: state.user,
        ..current_power_state()
    });
}

/// Thresholds on the time since the last activity, in increasing order.
pub(crate) struct Thresholds {
    idle: Duration,
    /// The idle timeout. `None` disables it.
    away: Option<Duration>,
}

impl Thresholds {
    /// `split_central_sleep_timeout_seconds` sets the time until the user
    /// counts as Away. 0 disables that timer.
    pub(crate) fn from_config() -> Self {
        let away = match SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS {
            0 => {
                info!("Power manager started, idle sleep disabled (timeout = 0)");
                None
            }
            secs => {
                info!("Power manager started with {}s idle timeout", secs);
                Some(Duration::from_secs(secs.into()))
            }
        };
        Self {
            // A timeout shorter than IDLE_AFTER goes from Typing straight to Away.
            idle: away.map_or(IDLE_AFTER, |a| IDLE_AFTER.min(a)),
            away,
        }
    }

    fn user_mode(&self, last_activity: Instant, now: Instant) -> UserMode {
        let elapsed = now.saturating_duration_since(last_activity);
        if self.away.is_some_and(|a| elapsed >= a) {
            UserMode::Away
        } else if elapsed >= self.idle {
            UserMode::Idle
        } else {
            UserMode::Typing
        }
    }

    /// When the user mode changes next without new activity.
    fn next_change(&self, last_activity: Instant, now: Instant) -> Option<Instant> {
        let elapsed = now.saturating_duration_since(last_activity);
        [Some(self.idle), self.away]
            .into_iter()
            .flatten()
            .find(|t| *t > elapsed)
            .map(|t| last_activity + t)
    }
}

/// The power manager of a unibody keyboard or split central, started by
/// `Keyboard::run` with [`Thresholds::from_config`].
pub(crate) async fn run_power_manager(thresholds: Thresholds) -> ! {
    let mut activity = ACTIVITY.receiver().expect("one power manager per node");
    // Subscribed before the first read of the connection status below, so no
    // change is lost. A lagging subscriber only skips to the newest event, and
    // the loop re-reads the full status anyway.
    let mut connection_events = ConnectionStatusChangeEvent::subscriber();
    let started = Instant::now();
    loop {
        let now = Instant::now();
        // `started` stands in for activity before the manager started.
        let last_activity = ACTIVITY.try_get().map_or(started, |a| a.max(started));
        let user = thresholds.user_mode(last_activity, now);
        // Only the active link counts. A suspended host stays routable, so it
        // is HostAsleep, not Unlinked. On BLE, the selected profile's host
        // counts as asleep after HID suspend.
        let status = crate::state::current_connection_status();
        let uplink = match status.decide_active() {
            None => Uplink::Unlinked,
            Some(ConnectionType::Usb) if status.usb == UsbState::Suspended => Uplink::HostAsleep,
            Some(ConnectionType::Ble) if status.selected_profile().host_suspended => Uplink::HostAsleep,
            Some(_) => Uplink::Live,
        };
        update(PowerState { user, uplink });
        // Every wake-up re-reads all inputs above, so which one fired doesn't
        // matter. Activity carries its own instant, so a timer racing it can't
        // cause a spurious transition. `Instant::MAX` never fires.
        let timer = Timer::at(thresholds.next_change(last_activity, now).unwrap_or(Instant::MAX));
        select3(activity.changed(), connection_events.next_event(), timer).await;
    }
}

#[cfg(test)]
mod tests {
    use embassy_futures::select::select;

    use super::*;
    use crate::test_support::test_block_on as block_on;

    /// A 1s idle timeout. Idle is clamped to it, so the user goes straight
    /// from Typing to Away.
    fn one_second() -> Thresholds {
        Thresholds {
            idle: Duration::from_secs(1),
            away: Some(Duration::from_secs(1)),
        }
    }

    /// Run the manager with a 1s idle timeout until `script` finishes.
    fn with_power_manager(script: impl core::future::Future<Output = ()>) {
        block_on(async {
            select(run_power_manager(one_second()), script).await;
        });
    }

    fn sleeping() -> bool {
        current_power_state().user.is_away()
    }

    #[test]
    fn keyboard_runs_configured_power_manager() {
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
                // Past the 5 s Idle threshold and, if one is configured, the idle timeout.
                Timer::after_secs(u64::from(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS).max(5) + 1).await;
                assert_eq!(sleeping(), SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS != 0);
                assert!(matches!(current_power_state().user, UserMode::Idle | UserMode::Away));
                report_activity();
                Timer::after_millis(1).await;
                assert_eq!(
                    current_power_state().user,
                    UserMode::Typing,
                    "the keyboard's power manager must process activity"
                );
            })
            .await;
        });
    }

    #[test]
    fn zero_timeout_disables_idle_sleep() {
        assert_eq!(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS, 0);
        block_on(async {
            select(run_power_manager(Thresholds::from_config()), async {
                Timer::after_secs(12).await;
                assert!(matches!(current_power_state().user, UserMode::Idle));
                assert!(!sleeping(), "no idle timer with timeout 0");
            })
            .await;
        });
    }

    #[test]
    fn user_mode_steps_through_idle_and_away() {
        let thresholds = Thresholds {
            idle: Duration::from_secs(1),
            away: Some(Duration::from_secs(2)),
        };
        block_on(async {
            select(run_power_manager(thresholds), async {
                Timer::after_millis(500).await;
                assert_eq!(current_power_state().user, UserMode::Typing);
                Timer::after_secs(1).await;
                assert_eq!(current_power_state().user, UserMode::Idle);
                assert_eq!(current_power_state().latency(), Latency::Standard);
                Timer::after_secs(1).await;
                assert_eq!(current_power_state().user, UserMode::Away);
                assert_eq!(current_power_state().latency(), Latency::Lazy);
                Timer::after_secs(30).await;
                assert_eq!(current_power_state().user, UserMode::Away, "Absent isn't derived yet");
            })
            .await;
        });
    }

    #[test]
    fn sleeps_when_idle_and_wakes_on_activity() {
        use crate::event::{EventSubscriber, SubscribableEvent};

        with_power_manager(async {
            let mut events = PowerStateEvent::subscriber();
            Timer::after_millis(900).await;
            assert!(!sleeping(), "still inside the idle timeout");

            Timer::after_millis(200).await;
            assert!(sleeping(), "idle timeout elapsed");
            assert!(events.next_event().await.user.is_away());

            report_activity();
            Timer::after_millis(10).await;
            assert!(!sleeping(), "activity wakes the keyboard");
            assert_eq!(events.next_event().await.user, UserMode::Typing);
        });
    }

    /// #1390: a host that disconnects while the keyboard is already asleep
    /// changes the latency, so the split link can re-apply its parameters.
    #[test]
    fn uplink_change_while_asleep_updates_the_latency() {
        use crate::event::{EventSubscriber, SubscribableEvent};

        with_power_manager(async {
            crate::state::set_usb_state(UsbState::Configured);
            Timer::after_millis(1100).await;
            assert_eq!(current_power_state().uplink, Uplink::Live);
            assert_eq!(current_power_state().latency(), Latency::Relaxed);

            let mut events = PowerStateEvent::subscriber();
            crate::state::set_usb_state(UsbState::Disabled);
            let state = events.next_event().await;
            assert!(state.user.is_away(), "a link change is not activity");
            assert_eq!(state.uplink, Uplink::Unlinked);
            assert_eq!(state.latency(), Latency::Lazy);

            crate::state::set_usb_state(UsbState::Configured);
            assert_eq!(events.next_event().await.latency(), Latency::Relaxed);
        });
    }

    #[test]
    fn suspended_usb_is_host_asleep() {
        with_power_manager(async {
            crate::state::set_usb_state(UsbState::Suspended);
            Timer::after_millis(10).await;
            assert_eq!(current_power_state().uplink, Uplink::HostAsleep);
            assert_eq!(
                current_power_state().user,
                UserMode::Typing,
                "host state is not user state"
            );
            assert_eq!(current_power_state().latency(), Latency::Relaxed);
        });
    }

    #[test]
    fn keyboard_activity_restarts_timeout_and_wakes_from_sleep() {
        use embassy_futures::select::select3;
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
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

            // `run_keyboard`, not `run`: `run` also starts the configured manager.
            select3(run_power_manager(one_second()), keyboard.run_keyboard(), script).await;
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
                // 1.8s of steady rolling, no key ever.
                for _ in 0..3 {
                    Timer::after_millis(600).await;
                    assert!(!sleeping(), "ball motion must restart the idle timeout");
                    publish_event(roll());
                    // Let the processor pick the event up before the next check.
                    Timer::after_millis(1).await;
                }
            };

            select3(run_power_manager(one_second()), processor.run(), script).await;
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
            select3(run_power_manager(one_second()), processor.run(), script).await;
        });
    }

    /// After an advertising timeout, BLE waits until the user types.
    #[test]
    fn wait_for_typing_ends_when_the_user_types() {
        use embassy_futures::select::Either;

        with_power_manager(async {
            report_activity();
            Timer::after_millis(10).await;
            let waited = select(wait_for_typing(), Timer::after_millis(100)).await;
            assert!(matches!(waited, Either::First(())), "a typing user ends it at once");

            Timer::after_secs(2).await;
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

    #[test]
    fn ble_host_suspend_is_host_asleep() {
        use rmk_types::ble::BleState;

        assert_eq!(SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS, 0);
        block_on(async {
            select(run_power_manager(Thresholds::from_config()), async {
                crate::state::set_ble_state(0, BleState::Connected);
                Timer::after_millis(10).await;
                assert_eq!(current_power_state().uplink, Uplink::Live);

                crate::state::set_ble_host_suspended(0, true);
                Timer::after_millis(10).await;
                assert_eq!(current_power_state().uplink, Uplink::HostAsleep);
                assert_eq!(current_power_state().latency(), Latency::Relaxed);
                assert!(!sleeping(), "a suspended host doesn't put the keyboard to sleep");

                crate::state::set_ble_host_suspended(0, false);
                Timer::after_millis(10).await;
                assert_eq!(current_power_state().uplink, Uplink::Live);
                assert_eq!(current_power_state().latency(), Latency::Standard);

                crate::state::set_ble_host_suspended(0, true);
                crate::state::set_ble_state(0, BleState::Inactive);
                crate::state::set_ble_state(0, BleState::Connected);
                Timer::after_millis(10).await;
                assert_eq!(
                    current_power_state().uplink,
                    Uplink::Live,
                    "a reconnect starts with the host awake"
                );
            })
            .await;
        });
    }
}
