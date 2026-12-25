# Event

RMK uses an event-driven architecture for communication between components. Events are type-safe messages that flow through channels, connecting input devices, processors, and the keyboard core.

```
┌───────────┐
│InputDevice│
└───────────┘
      │
   publish
      │
      ▼
┌───────────┐
│   Event   │◀─┐
└───────────┘  │
      │        │
  subscribe publish
      │        │
      ▼        │
┌───────────┐  │
│ Processor │──┘
└───────────┘
```

## Built-in Events

RMK provides built-in event types organized by category. All of them are exported from the `rmk::event` module:

**Input Events**:

- `KeyboardEvent` - Key press/release event from matrix or encoders
- `ModifierEvent` - Modifier key combination changes
- `PointingEvent` - Pointing device events (mouse movement, scroll)
- `PointingSetCpiEvent` - Request to set the CPI (resolution) of a pointing device by `device_id`
- `PointingProcessorEvent` - Switch a pointing device's `PointingMode` (cursor, scroll, sniper, caret)
- `ActionEvent` - The `Action` resolved from a key press/release, published before it is executed. `Again`/`Repeat` and `GraveEscape` arrive as the key they send, modifier keycodes and modifier-only `WM` as `Action::Modifier`, and empty actions as `Action::No`. `[event.action].subs` defaults to `0`; raise it in `keyboard.toml` before subscribing

**State Events**:

- `LayerChangeEvent` - Active layer changed
- `LedIndicatorEvent` - LED indicator state changed (NumLock, CapsLock, ScrollLock)
- `WpmUpdateEvent` - Words per minute updated
- `SleepStateEvent` - Sleep state changed

**Battery Events**:

- `BatteryAdcEvent` - Raw battery ADC reading
- `ChargingStateEvent` - Charging state changed
- `BatteryStatusEvent` - Battery status changed (includes level and charging status)

**Connection Events**:

- `ConnectionStatusChangeEvent` - Full `ConnectionStatus` snapshot (USB lifecycle, BLE profile/state/bond, preferred transport); fires on every transition.

**Split Keyboard Events** (when split is enabled):

- `PeripheralConnectedEvent` - Peripheral connection state changed
- `CentralConnectedEvent` - Connected to central state changed
- `PeripheralBatteryEvent` - Peripheral battery status changed
- `ClearPeerEvent` - BLE peer clearing event (BLE split builds only)

**Dongle Events** (when the `dongle` feature is enabled):

- `DongleStateEvent` - The dongle's link to its keyboard changed state (`DongleState`: searching, pairing, connected)

**DFU Events** (when a DFU feature like `dfu_rp` or `dfu_nrf` is enabled):

- `DfuStatusEvent` - DFU status changed (`DfuStatus`: idle, started, downloading, finished, error, lock waiting, unlocked)
- `DfuCmdEvent` - DFU command forwarded from the USB DFU proxy to the async updater task. Internal use only — published by the USB ISR, consumed by `FlashDfuHandler` (central) and `PeripheralManager` (peripheral passthrough). The base subscriber count is 1 for the local flash handler. RMK automatically adds one slot per configured split peripheral when `dfu_split` is enabled and one slot for `DfuLock` when `dfu_lock` is enabled.

## Defining Custom Events

Use the `#[event]` macro to define custom events:

```rust
use rmk::macros::event;

// Channel - each event consumed by ONE subscriber
#[event(channel_size = 2)]
#[derive(Clone, Copy, Debug)]
pub struct MyCustomEvent(pub u16);

// PubSub - each event received by ALL subscribers
#[event(channel_size = 2, subs = 4, pubs = 1)]
#[derive(Clone, Copy, Debug)]
pub struct AnotherEvent {
    pub value: u8,
}

// State - retains the latest value (Watch), deduplicates unchanged publishes,
// and implements `StateEvent::current()` for synchronous reads
#[event(state, subs = 4)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MyStateEvent(pub u8);
```

**Parameters:**

- `state` (optional flag): Stores the latest value in a `Watch` channel instead of a queue, automatically deduplicates unchanged publishes, and implements `StateEvent::current()`. Incompatible with `channel_size` and `pubs`.
- `channel_size` (optional): Buffer size of the event channel. Default is 8 for Channel, 1 for PubSub.
- `subs` (optional): Max subscribers. Default is 4 for PubSub and State. Specifying `subs` or `pubs` without `state` selects PubSub.
- `pubs` (optional): Max publishers (PubSub only). Default is 1.

::: note Channel types

- **Channel**: Each event is consumed by **one** subscriber. If multiple subscribers exist, only one receives each event.
- **PubSub**: Each event is broadcast to **all** subscribers. Specify `subs` or `pubs` to enable.
- **State**: Retains the latest value in a `Watch` channel, notifies subscribers only when the value changes, and lets any caller read the current snapshot synchronously via `StateEvent::current()` or `current_state::<E>()` without consuming a subscriber slot.
  :::

### Multi-event Enums

When a component produces multiple types of events, use `#[derive(Event)]` on an enum:

```rust
use rmk::event::{BatteryAdcEvent, PointingEvent};
use rmk::macros::Event;

#[derive(Event, Clone, Debug)]
pub enum NrfAdcEvent {
    Pointing(PointingEvent),
    Battery(BatteryAdcEvent),
}
```

When published, each variant is automatically routed to its underlying event channel.

## Publishing Events

Events are published using `publish_event` or `publish_event_async`:

```rust
use rmk::event::{publish_event, publish_event_async};

// Synchronous (immediate, non-blocking)
publish_event(MyCustomEvent(42));

// Asynchronous (awaitable, may block if channel is full)
publish_event_async(MyCustomEvent(42)).await;
```

`publish_event` never waits: on a full Channel the event is dropped, on a full PubSub the oldest unread event is overwritten, and on a State channel the latest value is updated and subscribers are woken when it changes. Use `publish_event_async` when every queued event must be delivered.

Discrete events (`Channel` and `PubSub`) are not retained: a subscriber sees nothing until the next publish. State events (`#[event(state)]`) and `ConnectionStatusChangeEvent` implement `StateEvent`: to start from the current value, subscribe first and then read `E::current()` (or `current_state::<E>()`).

## Related Documentation

- [Input Device](./input_device) - How to create input devices that publish events
- [Processor](./processor) - How to create processors that subscribe to events
- [Event Configuration](../configuration/event) - How to configure event channels in keyboard.toml
