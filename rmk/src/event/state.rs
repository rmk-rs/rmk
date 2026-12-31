//! Keyboard state events

use postcard::experimental::max_size::MaxSize;
use rmk_macro::event;
use rmk_types::led_indicator::LedIndicator;
use rmk_types::sleep::SleepState;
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
