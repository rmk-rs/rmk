//! Keyboard state events

use postcard::experimental::max_size::MaxSize;
use rmk_macro::event;
use rmk_types::led_indicator::LedIndicator;
use serde::{Deserialize, Serialize};

/// Topmost active layer index (changes to lower layers masked by a higher active layer do not emit updates).
#[event(state, subs = crate::ACTIVE_LAYER_EVENT_SUB_SIZE)]
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ActiveLayerEvent(pub u8);

impl ActiveLayerEvent {
    pub fn new(layer: u8) -> Self {
        Self(layer)
    }
}

impl_payload_wrapper!(ActiveLayerEvent, u8);

/// WPM state event
#[event(state, subs = crate::WPM_EVENT_SUB_SIZE)]
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WpmEvent(pub u16);

impl WpmEvent {
    pub fn new(wpm: u16) -> Self {
        Self(wpm)
    }
}

impl_payload_wrapper!(WpmEvent, u16);

/// LED indicator state changed event
#[event(state, subs = crate::LED_INDICATOR_EVENT_SUB_SIZE)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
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
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SleepState {
    /// The user is typing: every event needs minimal latency.
    #[default]
    Active,
    /// The user paused, and a host is listening or may connect soon.
    Idle,
    /// The user is gone past the sleep timeout, and a host is listening or may
    /// connect soon.
    Sleep,
    /// The user paused, and no host is listening: none is connected or
    /// advertised to, or it is suspended.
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

/// Sleep state changed event. Only the node's one writer publishes it, see the
/// [`sleep`](crate::sleep) module.
#[event(state, subs = crate::SLEEP_STATE_EVENT_SUB_SIZE)]
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SleepStateEvent(pub SleepState);

impl SleepStateEvent {
    pub fn new(state: SleepState) -> Self {
        Self(state)
    }
}

impl_payload_wrapper!(SleepStateEvent, SleepState);
