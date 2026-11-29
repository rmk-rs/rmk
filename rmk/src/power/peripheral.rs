//! The power state of a split peripheral.
//!
//! While linked, the peripheral takes the central's power state, received with
//! [`follow_central`]. A serial peripheral is always linked, so the central's
//! state is its only input and it runs no manager. A BLE peripheral can lose
//! its link, so it runs `ble::run_peripheral_power_manager`, which derives the
//! state from its own key and pointing events while unlinked.

use crate::power::PowerState;

/// Take the central's power state, received over the split link.
pub(crate) fn follow_central(state: PowerState) {
    #[cfg(feature = "_ble")]
    ble::CENTRAL.sender().send(state);
    // Without a manager, this is the only writer of the power state.
    #[cfg(not(feature = "_ble"))]
    super::update(state);
}

#[cfg(feature = "_ble")]
pub(crate) mod ble {
    use embassy_futures::select::{Either, select};
    use embassy_sync::watch::Watch;
    use embassy_time::{Duration, Instant, Timer};

    use crate::RawMutex;
    use crate::event::{CentralConnectedEvent, EventSubscriber, KeyboardEvent, PointingEvent, SubscribableEvent};
    use crate::power::{PowerState, Thresholds, Uplink, UserMode, current_power_state, update};

    /// The central's latest power state, from [`super::follow_central`].
    pub(super) static CENTRAL: Watch<RawMutex, PowerState, 1> = Watch::new();

    /// The power manager of a BLE split peripheral, started by
    /// `run_rmk_split_peripheral` with [`Thresholds::from_config`]. It
    /// alternates between managing the state locally while unlinked and
    /// following the central while linked.
    pub(crate) async fn run_peripheral_power_manager(thresholds: Thresholds) -> ! {
        let mut link = CentralConnectedEvent::subscriber();
        let mut central = CENTRAL.receiver().expect("one power manager per node");
        // The local timer's start. While linked it tracks the central's mode
        // changes, so losing the link isn't activity.
        let mut last_activity = Instant::now();
        loop {
            // A state that arrived before the link dropped is stale. One that
            // arrives while unlinked belongs to the next link, so it is kept.
            central.try_changed();

            // Unlinked: count this half's own key and pointing events, since it
            // doesn't run `Keyboard`. An unread subscriber would stall publishers.
            let manage_locally = async {
                let mut keys = KeyboardEvent::subscriber();
                let mut pointing = PointingEvent::subscriber();
                loop {
                    let now = Instant::now();
                    let user = thresholds.user_mode(last_activity, now);
                    update(PowerState {
                        user,
                        uplink: Uplink::Unlinked,
                    });
                    let input = select(keys.next_event(), pointing.next_event());
                    let timer = Timer::at(thresholds.next_change(last_activity, now).unwrap_or(Instant::MAX));
                    if let Either::First(_) = select(input, timer).await {
                        last_activity = Instant::now();
                    }
                }
            };
            select(manage_locally, async { while !link.next_event().await.connected {} }).await;

            // Linked: apply the central's state as it arrives. The central
            // changes mode when its user crosses a threshold, so its last
            // activity was that threshold ago.
            let follow = async {
                loop {
                    let state = central.changed().await;
                    if state.user != current_power_state().user {
                        let since = match state.user {
                            UserMode::Typing => Duration::from_secs(0),
                            UserMode::Idle => thresholds.idle,
                            UserMode::Away | UserMode::Absent => thresholds.away.unwrap_or(thresholds.idle),
                        };
                        let now = Instant::now();
                        last_activity = now.checked_sub(since).unwrap_or(Instant::MIN);
                    }
                    update(state);
                }
            };
            select(follow, async { while link.next_event().await.connected {} }).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use embassy_time::{Duration, Timer};

    use super::*;
    use crate::power::{Latency, Thresholds, Uplink, UserMode, current_power_state};
    use crate::test_support::test_block_on as block_on;

    #[cfg(not(feature = "_ble"))]
    #[test]
    fn serial_peripheral_takes_the_central_state() {
        block_on(async {
            follow_central(PowerState {
                user: UserMode::Typing,
                uplink: Uplink::HostAsleep,
            });
            assert_eq!(current_power_state().user, UserMode::Typing);
            assert_eq!(current_power_state().latency(), Latency::Relaxed);
        });
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn peripheral_follows_the_central_while_linked() {
        use embassy_futures::select::select;

        use crate::event::{CentralConnectedEvent, KeyboardEvent, publish_event};

        let central = |user, uplink| follow_central(PowerState { user, uplink });
        let thresholds = Thresholds {
            idle: Duration::from_secs(1),
            away: Some(Duration::from_secs(3)),
        };
        block_on(async {
            select(super::ble::run_peripheral_power_manager(thresholds), async {
                Timer::after_millis(10).await;
                assert_eq!(current_power_state().uplink, Uplink::Unlinked);

                publish_event(CentralConnectedEvent { connected: true });
                central(UserMode::Typing, Uplink::Live);
                Timer::after_secs(2).await;
                assert_eq!(
                    current_power_state().user,
                    UserMode::Typing,
                    "the central's mode, not the local timer"
                );
                assert_eq!(current_power_state().uplink, Uplink::Live);

                // The central's user stopped typing 1 s ago, and its host left.
                central(UserMode::Idle, Uplink::Unlinked);
                Timer::after_millis(10).await;
                assert_eq!(current_power_state().user, UserMode::Idle);
                assert_eq!(
                    current_power_state().latency(),
                    Latency::Standard,
                    "the central's latency"
                );

                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(
                    current_power_state().user,
                    UserMode::Idle,
                    "local keys don't override the central while linked"
                );

                publish_event(CentralConnectedEvent { connected: false });
                Timer::after_millis(10).await;
                assert_eq!(
                    current_power_state().user,
                    UserMode::Idle,
                    "losing the link isn't activity"
                );
                assert_eq!(current_power_state().uplink, Uplink::Unlinked);

                // Away 3 s after the central's last activity, not 3 s after the unlink.
                Timer::after_millis(1500).await;
                assert_eq!(current_power_state().user, UserMode::Idle);
                Timer::after_millis(600).await;
                assert_eq!(
                    current_power_state().user,
                    UserMode::Away,
                    "the local timer continues from the central's last activity"
                );

                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(10).await;
                assert_eq!(current_power_state().user, UserMode::Typing, "unlinked: local keys");
            })
            .await;
        });
    }

    /// The peripheral counts its own key and pointing events as activity.
    #[cfg(feature = "_ble")]
    #[test]
    fn peripheral_reports_local_key_activity() {
        use embassy_futures::select::select;

        use crate::event::{KeyboardEvent, publish_event};

        block_on(async {
            select(
                super::ble::run_peripheral_power_manager(Thresholds::from_config()),
                async {
                    Timer::after_secs(10).await;
                    assert!(current_power_state().user == UserMode::Idle);
                    publish_event(KeyboardEvent::key(0, 0, true));
                    Timer::after_millis(10).await;
                    assert_eq!(current_power_state().user, UserMode::Typing);
                },
            )
            .await;
        });
    }
}
