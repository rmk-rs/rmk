//! Event system for RMK
//!
//! This module provides:
//! - Event infrastructure (traits, publish/subscribe patterns, implementations)
//! - Built-in events (battery, connection, input, state, split, etc.)
//!
//! All discrete events use `PubSubChannel` (or `Channel`) for publish/subscribe
//! semantics, while retained state events (`#[event(state)]`) use `Watch` so
//! readers can query the latest value synchronously via [`StateEvent::current`].
//!
//! ## Module organization
//!
//! - `input`: Input events (keyboard, modifier, pointing device)
//! - `state`: Keyboard state events (layer, WPM, LED indicator, sleep)
//! - `battery`: Battery events (ADC, charging, battery status)
//! - `connection`: Connection events (USB/BLE, BLE status)
//! - `split`: Split keyboard events (peripheral/central connection)
//! - `dongle`: Dongle events (the dongle's link to its keyboard)

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::pubsub::{Error as PubSubError, ImmediatePublisher, Publisher, Subscriber};
use embassy_sync::{channel, watch};

/// Generates `Deref`, `From<Event> for Payload`, and `From<Payload> for Event`
/// for a newtype event struct wrapping a payload.
macro_rules! impl_payload_wrapper {
    ($event:ty, $payload:ty) => {
        impl core::ops::Deref for $event {
            type Target = $payload;
            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl From<$event> for $payload {
            fn from(event: $event) -> Self {
                event.0
            }
        }

        impl From<$payload> for $event {
            fn from(payload: $payload) -> Self {
                Self(payload)
            }
        }
    };
}

mod action;
mod battery;
mod connection;
#[cfg(feature = "_dfu")]
mod dfu;
#[cfg(feature = "dongle")]
mod dongle;
mod input;
#[cfg(feature = "split")]
mod split;
mod state;

pub use action::ActionEvent;
pub use battery::{BatteryAdcEvent, BatteryStatusEvent, ChargingStateEvent};
pub use connection::{ConnectionStatus, ConnectionStatusChangeEvent, ConnectionType};
#[cfg(feature = "_dfu")]
pub use dfu::{BLOCK_SIZE_DFU, DfuCmdEvent, DfuStatusEvent};
#[cfg(feature = "_dfu")]
pub(crate) use dfu::{DfuCmd, DfuTarget, MAX_DFU_ALTS};
#[cfg(feature = "dongle")]
pub(crate) use dongle::{DONGLE_EVENT_MAX, DongleEvent};
#[cfg(feature = "dongle")]
pub use dongle::{DongleState, DongleStateEvent};
pub use input::{
    Axis, AxisEvent, AxisValType, CaretConfig, CursorConfig, Direction, KeyboardEvent, KeyboardEventSource,
    ModifierEvent, PointingEvent, PointingMode, PointingProcessorEvent, PointingSetCpiEvent, RotaryEncoderPos,
    ScrollAxis, ScrollConfig, SniperConfig, TOUCH_MAX_CONTACTS, TouchContact, TouchEvent, TouchPos, TouchpadEvent,
};
#[cfg(all(feature = "split", feature = "_ble"))]
pub use split::ClearPeerEvent;
#[cfg(feature = "split")]
pub use split::{CentralConnectedEvent, PeripheralBatteryEvent, PeripheralConnectedEvent};
pub use state::{LayerChangeEvent, LedIndicatorEvent, SleepStateEvent, WpmUpdateEvent};

/// Trait for event publishers
pub trait EventPublisher {
    type Event;
    fn publish(&self, message: Self::Event);
}

/// Async version of event publisher trait
pub trait AsyncEventPublisher {
    type Event;
    async fn publish_async(&self, message: Self::Event);
}

/// Trait for event subscribers, event subscribers are always async
pub trait EventSubscriber {
    type Event;
    async fn next_event(&mut self) -> Self::Event;
}

// Timer-only processors keep the same run loops without allocating a channel or subscriber slot.
impl EventSubscriber for core::future::Pending<core::convert::Infallible> {
    type Event = core::convert::Infallible;

    async fn next_event(&mut self) -> Self::Event {
        self.await
    }
}

/// Trait for events that can be published.
pub trait PublishableEvent: Clone + Send {
    type Publisher: EventPublisher<Event = Self>;
    /// If this is true, `publish_event` will not do anything.
    /// This is used for events that are not subscribed to by anything, to exclude the publishing from compiled code.
    const PUBLISH_IS_NOOP: bool;

    fn publisher() -> Self::Publisher;
}

/// Async version of publishable event trait.
pub trait AsyncPublishableEvent: PublishableEvent {
    type AsyncPublisher: AsyncEventPublisher<Event = Self>;

    /// Errors when all `pubs` waker slots are taken, which happens only while
    /// the channel is full and `pubs` publishers are blocked on it.
    fn publisher_async() -> Result<Self::AsyncPublisher, PubSubError>;
}

/// Trait for events that can be subscribed to.
pub trait SubscribableEvent: Clone + Send {
    type Subscriber: EventSubscriber<Event = Self>;

    fn subscriber() -> Self::Subscriber;
}

/// Trait for state events that retain their latest value and can be read
/// synchronously without consuming a subscriber slot.
pub trait StateEvent: SubscribableEvent {
    fn current() -> Self;
}

/// Combined trait for events that support both publish and subscribe.
///
/// Most concrete event types implement this trait.
pub trait Event: PublishableEvent + SubscribableEvent {}

// Auto-implement Event for types that implement both publish and subscribe
impl<T: PublishableEvent + SubscribableEvent> Event for T {}

/// Async version of event trait
pub trait AsyncEvent: Event + AsyncPublishableEvent {}

impl<T: Event + AsyncPublishableEvent> AsyncEvent for T {}

// Implementations for embassy-sync PubSubChannel
impl<'a, M: RawMutex, T: Clone, const CAP: usize, const SUBS: usize, const PUBS: usize> EventPublisher
    for ImmediatePublisher<'a, M, T, CAP, SUBS, PUBS>
{
    type Event = T;
    fn publish(&self, message: T) {
        self.publish_immediate(message);
    }
}

impl<'a, M: RawMutex, T: Clone, const CAP: usize, const SUBS: usize, const PUBS: usize> AsyncEventPublisher
    for Publisher<'a, M, T, CAP, SUBS, PUBS>
{
    type Event = T;
    async fn publish_async(&self, message: T) {
        self.publish(message).await
    }
}

impl<'a, M: RawMutex, T: Clone, const CAP: usize, const SUBS: usize, const PUBS: usize> EventSubscriber
    for Subscriber<'a, M, T, CAP, SUBS, PUBS>
{
    type Event = T;
    async fn next_event(&mut self) -> Self::Event {
        self.next_message_pure().await
    }
}

// Implementations for embassy-sync Watch
impl<'a, M: RawMutex, T: Clone + PartialEq + Default, const N: usize> EventPublisher for watch::Sender<'a, M, T, N> {
    type Event = T;
    fn publish(&self, message: T) {
        self.send_if_modified(|slot| {
            let unchanged = match slot {
                Some(current) => *current == message,
                None => message == T::default(),
            };
            if unchanged {
                false
            } else {
                *slot = Some(message.clone());
                true
            }
        });
    }
}

impl<'a, M: RawMutex, T: Clone + PartialEq + Default, const N: usize> AsyncEventPublisher
    for watch::Sender<'a, M, T, N>
{
    type Event = T;
    async fn publish_async(&self, message: T) {
        self.publish(message);
    }
}

impl<'a, M: RawMutex, T: Clone, const N: usize> EventSubscriber for watch::Receiver<'a, M, T, N> {
    type Event = T;
    async fn next_event(&mut self) -> Self::Event {
        self.changed().await
    }
}

// Implementation for embassy-sync Channel
impl<'a, M: RawMutex, T: Clone, const N: usize> EventPublisher for channel::Sender<'a, M, T, N> {
    type Event = T;
    fn publish(&self, message: T) {
        if self.try_send(message).is_err() {
            error!("Send event to Channel error, channel is full");
        }
    }
}

impl<'a, M: RawMutex, T: Clone, const N: usize> AsyncEventPublisher for channel::Sender<'a, M, T, N> {
    type Event = T;
    async fn publish_async(&self, message: T) {
        self.send(message).await
    }
}

impl<'a, M: RawMutex, T: Clone, const N: usize> EventSubscriber for channel::Receiver<'a, M, T, N> {
    type Event = T;
    async fn next_event(&mut self) -> Self::Event {
        self.receive().await
    }
}

/// Publish an event (non-blocking, may drop if buffer full)
///
/// Example: `publish_event(KeyboardEvent::key(0, 0, true))`
pub fn publish_event<E: PublishableEvent>(e: E) {
    if !E::PUBLISH_IS_NOOP {
        E::publisher().publish(e);
    }
}

/// Read the latest value of a state event without consuming a subscriber slot.
///
/// Example: `current_state::<BatteryStatusEvent>()`
pub fn current_state<E: StateEvent>() -> E {
    E::current()
}

/// Publish an event with backpressure (waits if buffer full)
///
/// Example: `publish_event_async(KeyboardEvent::key(0, 0, true)).await`
pub async fn publish_event_async<E: AsyncPublishableEvent>(e: E) {
    if !E::PUBLISH_IS_NOOP {
        let publisher = match E::publisher_async() {
            Ok(p) => p,
            Err(_) => {
                // All `pubs` waker slots are held by publishers blocked on a full
                // channel; there is no waker for a freed slot, so poll briefly.
                warn!("publisher slots exhausted, consider raising [event] pubs in keyboard.toml");
                loop {
                    embassy_time::Timer::after_millis(1).await;
                    if let Ok(p) = E::publisher_async() {
                        break p;
                    }
                }
            }
        };
        publisher.publish_async(e).await;
    }
}

#[cfg(test)]
mod tests {
    use rmk_macro::event;

    use super::{EventSubscriber, PublishableEvent, StateEvent, SubscribableEvent, current_state, publish_event};
    use crate::test_support::test_block_on;

    #[event(state, subs = 2)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct TestStateEvent(u8);

    #[event(state, subs = 0)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct ZeroSubStateEvent(u8);

    #[test]
    fn state_event_retains_latest_value_and_deduplicates_notifications() {
        TestStateEvent::publisher().clear();
        assert_eq!(TestStateEvent::current(), TestStateEvent(0));
        assert_eq!(current_state::<TestStateEvent>(), TestStateEvent(0));

        // Publishing the initial Default value on a fresh/cleared state must not wake subscribers.
        let mut sub = TestStateEvent::subscriber();
        publish_event(TestStateEvent(0));
        assert_eq!(sub.try_changed(), None);

        publish_event(TestStateEvent(10));
        assert_eq!(TestStateEvent::current(), TestStateEvent(10));
        assert_eq!(test_block_on(sub.next_event()), TestStateEvent(10));

        // Subscribing aligns with the current value, so unchanged publishes do not wake it.
        let mut late_sub = TestStateEvent::subscriber();
        assert_eq!(late_sub.try_changed(), None);

        publish_event(TestStateEvent(10));
        assert_eq!(late_sub.try_changed(), None);

        publish_event(TestStateEvent(20));
        assert_eq!(TestStateEvent::current(), TestStateEvent(20));
        assert_eq!(test_block_on(late_sub.next_event()), TestStateEvent(20));
        assert_eq!(late_sub.try_changed(), None);
    }

    #[test]
    fn state_event_with_zero_subscribers_still_retains_value() {
        ZeroSubStateEvent::publisher().clear();
        assert_eq!(ZeroSubStateEvent::current(), ZeroSubStateEvent(0));

        publish_event(ZeroSubStateEvent(42));
        assert_eq!(ZeroSubStateEvent::current(), ZeroSubStateEvent(42));
    }
}
