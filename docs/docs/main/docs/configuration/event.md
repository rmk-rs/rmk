# Event Configuration

RMK allows you to tune event channel parameters in `keyboard.toml` based on your specific needs and hardware constraints.

For an overview of events and how to define custom events, see the [Event](../features/event) documentation.

## Configuration Parameters

Each discrete event channel has three configurable parameters:

- **`channel_size`**: Buffer size - how many events can be queued
- **`pubs`**: Number of publishers - how many concurrent tasks can publish
- **`subs`**: Number of subscribers - how many concurrent tasks can subscribe

Retained state events (`#[event(state)]`) keep only their latest value, so they accept **`subs`** only.

Each event has default values for typical use cases. You can view all defaults in [`rmk-config/src/default_config/event_default.toml`](https://github.com/rmk-rs/rmk/blob/main/rmk-config/src/default_config/event_default.toml).

The `subs` defaults cover the subscribers that every keyboard needs. RMK adds the subscribers that optional features and devices need on top of `subs`, whether `subs` comes from the defaults or from your `[event.<name>]` entry. For example:

- The internal `_ble` feature, which every BLE chip feature enables, adds 1 to `keyboard` and `pointing`.
- The `split` feature adds 1 to `led_indicator` for each split peripheral.
- The `display` feature adds 1 to `wpm`, `modifier`, `sleep_state`, `active_layer`, `battery_status`, and `led_indicator`.
- Each configured joystick or pointing sensor adds 1 to `pointing`.

For the complete list, see [`subscriber_default.toml`](https://github.com/rmk-rs/rmk/blob/main/rmk-config/src/default_config/subscriber_default.toml) for fixed per-feature counts, and [`build_constants.rs`](https://github.com/rmk-rs/rmk/blob/main/rmk-config/src/resolved/build_constants.rs) for counts that depend on your `keyboard.toml`.

If you add your own subscribers, increase `subs` from its default by the number you add. Don't count the built-in subscribers.

## Configuration Syntax

Add an `[event]` section to your `keyboard.toml`:

```toml
[event]
# Configure specific parameters for individual events
event_name.channel_size = <value>
event_name.pubs = <value>
event_name.subs = <value>
```

**Examples:**

```toml
[event]
# Increase key event buffer for fast typing
keyboard.channel_size = 32

# Add more subscribers for multiple displays monitoring layer changes
active_layer.subs = 8

# Reduce subscribers to save memory on constrained devices
keyboard.subs = 2
led_indicator.subs = 2

# Configure multiple parameters for one event
peripheral_battery.channel_size = 4
peripheral_battery.subs = 4
```

## Configurable Event Names

| Config Name                | Event Type                    | Default Notes                   |
| -------------------------- | ----------------------------- | ------------------------------- |
| **Input Events**           |                               |                                 |
| `keyboard`                 | `KeyboardEvent`               | channel_size=16, pubs=4, subs=3 |
| `modifier`                 | `ModifierEvent`               | channel_size=8, subs=2          |
| `pointing`                 | `PointingEvent`               | channel_size=8, pubs=4, subs=2  |
| **State Events**           |                               |                                 |
| `active_layer`             | `ActiveLayerEvent`            | subs only (default 1)           |
| `wpm`                      | `WpmEvent`                    | subs only (default 1)           |
| `led_indicator`            | `LedIndicatorEvent`           | subs only (default 3)           |
| `sleep_state`              | `SleepStateEvent`             | subs only (default 1)           |
| **Battery Events**         |                               |                                 |
| `battery_adc`              | `BatteryAdcEvent`             | channel_size=2                  |
| `charging_state`           | `ChargingStateEvent`          | channel_size=2                  |
| `battery_status`           | `BatteryStatusEvent`          | subs only (default 0)           |
| **Connection Events**      |                               |                                 |
| `connection_status_change` | `ConnectionStatusChangeEvent` | channel_size=2, pubs=2          |
| **Split Events**           |                               |                                 |
| `peripheral_connected`     | `PeripheralConnectedEvent`    |                                 |
| `central_connected`        | `CentralConnectedEvent`       | subs only (default 1)           |
| `peripheral_battery`       | `PeripheralBatteryEvent`      | channel_size=2, subs=2          |
| `clear_peer`               | `ClearPeerEvent`              | subs=0                          |
| **Dongle Events**          |                               |                                 |
| `dongle_state`             | `DongleStateEvent`            | subs only (default 0)           |
| **DFU Events**             |                               |                                 |
| `dfu_status`               | `DfuStatusEvent`              | channel_size=2                  |
| `dfu_cmd`                  | `DfuCmdEvent`                 | channel_size=4, subs=1 (+`num_split_peripherals` for `dfu_split`, +1 for `dfu_lock`) |
| **Action Events**          |                               |                                 |
| `action`                   | `ActionEvent`                 | channel_size=16, subs=0         |

Unlisted parameters default to `1`. The `subs` values are base counts before the feature bumps described above.

## Related Documentation

- [Event](../features/event) - Event concepts, built-in events, and custom event definition
- [Input Device](../features/input_device) - How to create input devices that publish events
- [Processor](../features/processor) - How to create processors that subscribe to events
