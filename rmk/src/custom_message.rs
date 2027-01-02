//! Application-defined messages between the boards of one keyboard, routed by
//! [`CustomMessageTarget`].

use postcard::experimental::max_size::MaxSize;
use rmk_macro::event;
use serde::{Deserialize, Serialize};

#[cfg(any(feature = "_ble", feature = "split"))]
use crate::event::EventSubscriber;
#[cfg(feature = "_ble")]
use crate::event::SubscribableEvent;
use crate::event::publish_event;

/// Target receiver of a custom message.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum CustomMessageTarget {
    Dongle,
    Central,
    Peripherals,
}

/// A custom message defined by users.
#[event(
    channel_size = crate::CUSTOM_MESSAGE_EVENT_CHANNEL_SIZE,
    pubs = crate::CUSTOM_MESSAGE_EVENT_PUB_SIZE,
    subs = crate::CUSTOM_MESSAGE_EVENT_SUB_SIZE
)]
#[derive(Serialize, Deserialize, Clone, Debug, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CustomMessage {
    pub data: heapless::Vec<u8, { crate::MAX_CUSTOM_MESSAGE_SIZE }>,
    pub target: CustomMessageTarget,
}

impl CustomMessage {
    /// `Err` when `data` is longer than `max_custom_message_size`.
    pub fn new(data: &[u8], target: CustomMessageTarget) -> Result<Self, heapless::CapacityError> {
        Ok(Self {
            data: heapless::Vec::from_slice(data)?,
            target,
        })
    }
}

/// A custom message on its way out.
///
/// This event is mainly used in centrals, which receives [`CustomMessage`] and forwards it.
/// The [`CustomMessage`] cannot be reused to prevent the infinite event loop. Use [`CustomMessageOut`] instead.
#[event(
    channel_size = crate::CUSTOM_MESSAGE_OUT_EVENT_CHANNEL_SIZE,
    pubs = crate::CUSTOM_MESSAGE_OUT_EVENT_PUB_SIZE,
    subs = crate::CUSTOM_MESSAGE_OUT_EVENT_SUB_SIZE
)]
#[derive(Clone, Debug)]
pub(crate) struct CustomMessageOut(pub(crate) CustomMessage);

/// Queue `message` on every link this board has.
pub fn send(message: CustomMessage) {
    publish_event(CustomMessageOut(message));
}

/// The next outgoing message for `target`, skipping those for other targets.
#[cfg(all(feature = "split", not(feature = "_ble")))]
pub(crate) async fn next_for(
    sub: &mut impl EventSubscriber<Event = CustomMessageOut>,
    target: CustomMessageTarget,
) -> CustomMessage {
    loop {
        let message = sub.next_event().await.0;
        if message.target == target {
            return message;
        }
    }
}

// Forward and write out the custom message.
#[cfg(feature = "_ble")]
pub(crate) async fn forward<E>(target: Option<CustomMessageTarget>, write: impl AsyncFn(&[u8]) -> Result<(), E>) {
    let mut sub = CustomMessageOut::subscriber();
    let mut buf = [0u8; CustomMessage::POSTCARD_MAX_SIZE];
    loop {
        let message = sub.next_event().await.0;
        if let Some(target) = target
            && message.target != target
        {
            continue;
        }
        let Ok(encoded) = postcard::to_slice(&message, &mut buf) else {
            continue;
        };
        if write(encoded).await.is_err() {
            warn!("Custom message write failed, dropped");
        }
    }
}
