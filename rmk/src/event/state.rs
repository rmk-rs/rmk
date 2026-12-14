//! Keyboard state events

use postcard::experimental::max_size::MaxSize;
use rmk_macro::event;
use rmk_types::led_indicator::LedIndicator;
use serde::{Deserialize, Serialize};

/// Active layer changed event
#[event(channel_size = crate::LAYER_CHANGE_EVENT_CHANNEL_SIZE, pubs = crate::LAYER_CHANGE_EVENT_PUB_SIZE, subs = crate::LAYER_CHANGE_EVENT_SUB_SIZE)]
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LayerChangeEvent(pub u8);

impl LayerChangeEvent {
    pub fn new(layer: u8) -> Self {
        Self(layer)
    }
}

impl_payload_wrapper!(LayerChangeEvent, u8);

/// WPM updated event
#[event(channel_size = crate::WPM_UPDATE_EVENT_CHANNEL_SIZE, pubs = crate::WPM_UPDATE_EVENT_PUB_SIZE, subs = crate::WPM_UPDATE_EVENT_SUB_SIZE)]
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WpmUpdateEvent(pub u16);

impl WpmUpdateEvent {
    pub fn new(wpm: u16) -> Self {
        Self(wpm)
    }
}

impl_payload_wrapper!(WpmUpdateEvent, u16);

/// LED indicator state changed event
#[event(channel_size = crate::LED_INDICATOR_EVENT_CHANNEL_SIZE, pubs = crate::LED_INDICATOR_EVENT_PUB_SIZE, subs = crate::LED_INDICATOR_EVENT_SUB_SIZE)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LedIndicatorEvent(pub LedIndicator);

impl LedIndicatorEvent {
    pub fn new(indicator: LedIndicator) -> Self {
        Self(indicator)
    }
}

impl_payload_wrapper!(LedIndicatorEvent, LedIndicator);

/// How much power the keyboard may save right now, from most to least
/// responsive. A split central sends it to its peripherals and a keyboard to
/// its dongle.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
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
    /// The user is gone past the off timeout, and USB is unplugged: the radio
    /// and links are down, and only local activity wakes the keyboard.
    Off,
}

impl SleepState {
    /// Whether nobody needs a fast response: the user is gone or no host listens.
    pub fn is_sleeping(self) -> bool {
        match self {
            SleepState::Active | SleepState::Idle => false,
            SleepState::Sleep | SleepState::Dormant | SleepState::Off => true,
        }
    }

    /// Whether the radio and links are down.
    pub fn is_off(self) -> bool {
        self == SleepState::Off
    }
}

/// Sleep state changed event. Each node's state has one writer, so it can be
/// subscribed to but not published.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SleepStateEvent(pub SleepState);

impl SleepStateEvent {
    pub fn new(state: SleepState) -> Self {
        Self(state)
    }
}

impl_payload_wrapper!(SleepStateEvent, SleepState);
