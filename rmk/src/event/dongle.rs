use postcard::experimental::max_size::MaxSize;
use rmk_macro::{Event, event};
use serde::{Deserialize, Serialize};

#[cfg(feature = "split")]
use crate::event::PeripheralBatteryEvent;
use crate::event::{ActionEvent, BatteryStatusEvent, LayerChangeEvent, ModifierEvent, SleepStateEvent, WpmUpdateEvent};

pub(crate) const DONGLE_EVENT_MAX: usize = DongleEvent::POSTCARD_MAX_SIZE;

/// Keyboard events sent from the keyboard to the dongle (transport-agnostic).
#[derive(Event, Serialize, Deserialize, Clone, Copy, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum DongleEvent {
    Action(ActionEvent),
    Modifier(ModifierEvent),
    Layer(LayerChangeEvent),
    Wpm(WpmUpdateEvent),
    Sleep(SleepStateEvent),
    Battery(BatteryStatusEvent),
    #[cfg(feature = "split")]
    PeripheralBattery(PeripheralBatteryEvent),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DongleState {
    /// Waiting for the bonded keyboard to connect.
    #[default]
    Searching,
    /// The pairing window is open.
    Pairing,
    /// The bonded keyboard is connected. Relaying the keyboard to the USB host.
    Connected,
}

#[event(channel_size = crate::DONGLE_STATE_EVENT_CHANNEL_SIZE, pubs = crate::DONGLE_STATE_EVENT_PUB_SIZE, subs = crate::DONGLE_STATE_EVENT_SUB_SIZE)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DongleStateEvent(pub DongleState);

impl_payload_wrapper!(DongleStateEvent, DongleState);
