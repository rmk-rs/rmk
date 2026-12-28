//! The keyboard's dongle event service.

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::signal::Signal;
use trouble_host::prelude::{DefaultPacketPool, GattConnection};

use crate::ble::ble_server::Server;
#[cfg(feature = "split")]
use crate::event::PeripheralBatteryEvent;
use crate::event::{
    ActionEvent, ActiveLayerEvent, BatteryStatusEvent, DONGLE_EVENT_MAX, DongleEvent, ModifierEvent, SleepStateEvent,
    WpmEvent,
};

/// Stream keyboard events to the dongle until the connection drops.
///
/// `subscribed` tells when the dongle subscribed to the events: what is sent
/// earlier is lost, so it gets the current sleep state then.
pub(crate) async fn run(
    server: &Server<'_>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    subscribed: &Signal<NoopRawMutex, ()>,
) {
    use embassy_sync::channel::Channel;
    use futures::FutureExt;

    #[cfg(feature = "custom_message")]
    use crate::custom_message::CustomMessageTarget;
    use crate::event::{EventSubscriber, StateEvent, SubscribableEvent};

    let queue: Channel<NoopRawMutex, DongleEvent, 8> = Channel::new();
    let mut action = ActionEvent::subscriber();
    let mut modifier = ModifierEvent::subscriber();
    let mut layer = ActiveLayerEvent::subscriber();
    let mut wpm = WpmEvent::subscriber();
    let mut sleep = SleepStateEvent::subscriber();
    let mut battery = BatteryStatusEvent::subscriber();
    #[cfg(feature = "split")]
    let mut peripheral_battery = PeripheralBatteryEvent::subscriber();

    let queue_events = async {
        loop {
            let event = crate::select_biased_with_feature! {
                _ = subscribed.wait().fuse() => DongleEvent::Sleep(SleepStateEvent::current()),
                e = action.next_event().fuse() => DongleEvent::Action(e),
                e = modifier.next_event().fuse() => DongleEvent::Modifier(e),
                e = layer.next_event().fuse() => DongleEvent::Layer(e),
                e = wpm.next_event().fuse() => DongleEvent::Wpm(e),
                e = sleep.next_event().fuse() => DongleEvent::Sleep(e),
                e = battery.next_event().fuse() => DongleEvent::Battery(e),
                with_feature("split"): e = peripheral_battery.next_event().fuse() => DongleEvent::PeripheralBattery(e),
            };
            if matches!(event, DongleEvent::Action(_) | DongleEvent::Modifier(_))
                && crate::state::current_profile() != crate::channel::DONGLE_PROFILE
            {
                continue;
            }
            let _ = queue.try_send(event);
        }
    };

    let notify_events = async {
        let mut buf = [0u8; DONGLE_EVENT_MAX];
        loop {
            let event = queue.receive().await;
            if let Ok(encoded) = postcard::to_slice(&event, &mut buf) {
                let _ = server.dongle_event_service.event.notify_raw(conn, encoded, false).await;
            }
        }
    };

    #[cfg(feature = "custom_message")]
    let forward_custom_message = async {
        let custom_to_dongle = &server.dongle_event_service.custom_to_dongle;
        crate::custom_message::forward(Some(CustomMessageTarget::Dongle), async |encoded| {
            custom_to_dongle.notify_raw(conn, encoded, false).await
        })
        .await
    };

    #[cfg(not(feature = "custom_message"))]
    embassy_futures::join::join(queue_events, notify_events).await;
    #[cfg(feature = "custom_message")]
    embassy_futures::join::join3(queue_events, notify_events, forward_custom_message).await;
}
