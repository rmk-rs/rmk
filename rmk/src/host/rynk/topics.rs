//! Rynk topic publishers.
//!
//! Topics are firmware -> host event publishing channels. The wire-facing
//! [`TopicEvent`] union and its `encode` live in `rmk-types`, generated from
//! the protocol's topic table; this module only subscribes to the internal
//! RMK events and forwards their values into it.

use futures::FutureExt;
use rmk_types::protocol::rynk::TopicEvent;

use crate::event::{
    ActiveLayerEvent, BatteryStatusEvent, ConnectionStatusChangeEvent, EventSubscriber, LedIndicatorEvent,
    SleepStateEvent, StateEvent, SubscribableEvent, WpmEvent,
};

pub(super) struct TopicSubscribers {
    layer: <ActiveLayerEvent as SubscribableEvent>::Subscriber,
    wpm: <WpmEvent as SubscribableEvent>::Subscriber,
    conn: <ConnectionStatusChangeEvent as SubscribableEvent>::Subscriber,
    sleep: <SleepStateEvent as SubscribableEvent>::Subscriber,
    /// What the host last heard: several sleep states map to the same `bool`.
    sleeping: bool,
    led: <LedIndicatorEvent as SubscribableEvent>::Subscriber,
    battery: <BatteryStatusEvent as SubscribableEvent>::Subscriber,
}

impl TopicSubscribers {
    pub(super) fn new() -> Self {
        Self {
            layer: ActiveLayerEvent::subscriber(),
            wpm: WpmEvent::subscriber(),
            conn: ConnectionStatusChangeEvent::subscriber(),
            sleep: SleepStateEvent::subscriber(),
            sleeping: SleepStateEvent::current().is_sleeping(),
            led: LedIndicatorEvent::subscriber(),
            battery: BatteryStatusEvent::subscriber(),
        }
    }

    /// Await the next topic event to forward to the host.
    /// Each value's current snapshot is owned by its producer,
    /// this only forwards change notifications onto the wire.
    pub(super) async fn next_event(&mut self) -> TopicEvent {
        loop {
            return crate::select_biased_with_feature! {
                e = self.layer.next_event().fuse() => TopicEvent::LayerChange(*e),
                e = self.wpm.next_event().fuse() => TopicEvent::WpmUpdate(*e),
                e = self.conn.next_event().fuse() => TopicEvent::ConnectionChange(e.0),
                e = self.sleep.next_event().fuse() => {
                    let sleeping = e.is_sleeping();
                    if sleeping == self.sleeping {
                        continue;
                    }
                    self.sleeping = sleeping;
                    TopicEvent::SleepState(sleeping)
                },
                e = self.led.next_event().fuse() => TopicEvent::LedIndicatorChange(*e),
                e = self.battery.next_event().fuse() => TopicEvent::BatteryStatusChange(*e),
            };
        }
    }
}
