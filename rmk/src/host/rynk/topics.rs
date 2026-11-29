//! Rynk topic publishers.
//!
//! Topics are firmware -> host event publishing channels. The wire-facing
//! [`TopicEvent`] union and its `encode` live in `rmk-types`, generated from
//! the protocol's topic table; this module only subscribes to the internal
//! RMK events and forwards their values into it.

use futures::FutureExt;
use rmk_types::protocol::rynk::TopicEvent;

use crate::event::{
    BatteryStatusEvent, ConnectionStatusChangeEvent, EventSubscriber, LayerChangeEvent, LedIndicatorEvent,
    PowerStateEvent, SubscribableEvent, WpmUpdateEvent,
};
use crate::power::current_power_state;

pub(super) struct TopicSubscribers {
    layer: <LayerChangeEvent as SubscribableEvent>::Subscriber,
    wpm: <WpmUpdateEvent as SubscribableEvent>::Subscriber,
    conn: <ConnectionStatusChangeEvent as SubscribableEvent>::Subscriber,
    power: <PowerStateEvent as SubscribableEvent>::Subscriber,
    /// The wire carries only "sleeping or not": forward changes of that alone.
    sent_sleeping: bool,
    led: <LedIndicatorEvent as SubscribableEvent>::Subscriber,
    battery: <BatteryStatusEvent as SubscribableEvent>::Subscriber,
}

impl TopicSubscribers {
    pub(super) fn new() -> Self {
        Self {
            layer: LayerChangeEvent::subscriber(),
            wpm: WpmUpdateEvent::subscriber(),
            conn: ConnectionStatusChangeEvent::subscriber(),
            power: PowerStateEvent::subscriber(),
            sent_sleeping: current_power_state().user.is_away(),
            led: LedIndicatorEvent::subscriber(),
            battery: BatteryStatusEvent::subscriber(),
        }
    }

    /// Await the next topic event to forward to the host.
    /// Each value's current snapshot is owned by its producer,
    /// this only forwards change notifications onto the wire.
    pub(super) async fn next_event(&mut self) -> TopicEvent {
        loop {
            let event = crate::select_biased_with_feature! {
                e = self.layer.next_event().fuse() => TopicEvent::LayerChange(*e),
                e = self.wpm.next_event().fuse() => TopicEvent::WpmUpdate(*e),
                e = self.conn.next_event().fuse() => TopicEvent::ConnectionChange(e.0),
                e = self.power.next_event().fuse() => TopicEvent::SleepState(e.user.is_away()),
                e = self.led.next_event().fuse() => TopicEvent::LedIndicatorChange(*e),
                e = self.battery.next_event().fuse() => TopicEvent::BatteryStatusChange(*e),
            };
            if let TopicEvent::SleepState(sleeping) = event {
                if sleeping == self.sent_sleeping {
                    continue;
                }
                self.sent_sleeping = sleeping;
            }
            return event;
        }
    }
}
