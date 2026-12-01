# Sleep state

The sleep state says how much power a node may save right now. It replaces the single sleep `bool` RMK used before and keeps its names: `rmk::sleep`, `SleepStateEvent` and the `sleep_state` settings. The code is in `rmk/src/sleep.rs`.

## Why

The sleep `bool` said too little, so consumers rebuilt their own view from it plus other globals such as `active_transport()`. Two bugs came from that:

- **#1390:** the split central picked its link parameters from `active_transport()` once, when the keyboard went to sleep. A host that disconnected or reconnected during sleep changed nothing.
- **#1439:** on the central, an advertising timeout went through `request_sleep()`, which did nothing with the default sleep timeout of 0. On the peripheral, the same timeout published sleep directly.

## The concept

Each node has one sleep manager, the only writer of its sleep state. The manager derives the state from two inputs, and consumers only see the state:

- **Activity:** the time since the last key press, pointing motion or other user input.
- **Host listening:** whether the active host link is connected and not suspended.

```mermaid
flowchart LR
    act["Activity<br/>report_activity()"] --> m
    conn["ConnectionStatus<br/>active transport, USB suspend,<br/>BLE host_suspended"] --> m
    m["Sleep manager<br/>idle threshold, sleep timeout"] --> ev(["SleepStateEvent<br/>Active, Idle, Sleep, Dormant"])
    ev --> link["Split link parameters"]
    ev --> disp["Display, pointing sensor,<br/>battery service, rynk"]
    ev --> adv["Advertising, peer scanning"]
    ev --> fwd["Followers<br/>split peripheral, dongle"]
```

*Figure 1: the manager turns two inputs into one state, and every consumer maps the state to its own settings.*

### The levels

| Level | When | What it allows |
|---|---|---|
| `Active` | Activity less than 5 s ago | Nothing: every event needs minimal latency. |
| `Idle` | Paused, a host is listening | Savings the user doesn't notice. Today, none. |
| `Sleep` | Past the sleep timeout, a host is listening | Savings that are cheap to undo: a slower split link, the display off, the sensor in low power. |
| `Dormant` | Paused, no host is listening: none is connected, or it is suspended | The deepest savings that keep the links: the slowest split link, no peripheral scanning. |

`SleepState::is_asleep()` is true for `Sleep` and `Dormant`, which is what "sleeping" meant before.

### The rules

```rust
let elapsed = now.saturating_duration_since(last_activity);
update(if elapsed < idle {
    SleepState::Active
} else if !host_listening {
    // Without a listening host, nothing needs a fast response.
    SleepState::Dormant
} else if sleep_timeout.is_some_and(|t| elapsed >= t) {
    SleepState::Sleep
} else {
    SleepState::Idle
});
```

| Host | Typing | Paused 5 s | Past the sleep timeout |
|---|---|---|---|
| Listening | `Active` | `Idle` | `Sleep` |
| Suspended or none | `Active` | `Dormant` | `Dormant` |

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Active
    Active --> Idle: paused 5 s, host listening
    Active --> Dormant: paused 5 s, no host listening
    Idle --> Sleep: sleep timeout
    Idle --> Dormant: host lost or suspended
    Sleep --> Dormant: host lost or suspended
    Dormant --> Idle: host returns, before the sleep timeout
    Dormant --> Sleep: host returns, after the sleep timeout
    Idle --> Active: activity
    Sleep --> Active: activity
    Dormant --> Active: activity
```

*Figure 2: transitions. The timers count from the last activity, and any activity returns to `Active`.*

- The sleep timeout is `split_central_sleep_timeout_seconds`; 0 disables it. The 5 s idle threshold is clamped to it.
- A host change isn't activity: it moves the state between `Idle`, `Sleep` and `Dormant`, never to `Active`.
- A key press while the host is suspended makes the state `Active`, so the key travels at full speed and triggers the remote wakeup.

### Where a timeout belongs

A timeout belongs in the manager only if every consumer has to agree on it, like "the user is gone". A timeout that describes a module's own job stays in the module. The 300 s advertising timeout is one: it says how long to try to reach a host, not whether the user is there. After it, the Bluetooth module waits with `wait_for_typing()` until the state is `Active`, then advertises again. Advertising ending doesn't change the state.

## The sleep manager

A unibody keyboard or split central runs `run_sleep_manager()`, started by `Keyboard::run`. It wakes on three inputs and re-reads all of them each time, so it doesn't matter which one fired:

- **Activity:** a `Watch` holding the instant of the last activity, written by `report_activity()`. The callers are `Keyboard` for every key event, `PointingProcessor` for motion of its device, `JoystickProcessor` for non-zero cursor motion, and the BLE split central for peripheral input.
- **Connection status:** `ConnectionStatusChangeEvent`. Only the active link counts: USB is not listening while `Suspended`, BLE while the selected profile's `host_suspended` is set.
- **The next threshold:** a timer at the time the state can change next without new activity, or `Instant::MAX`.

`BleStatus::host_suspended` is set per profile by HID `SUSPEND`, and cleared by `EXIT_SUSPEND`, the macOS CCCD write and leaving `Connected`. Routing ignores it, as it ignores USB suspend.

Every change is published as `SleepStateEvent(SleepState)`. `current_sleep_state()` returns the current state; subscribe first, then read.

## Consumers

| Module | Behavior |
|---|---|
| `split/ble/central.rs`, link | `Active` and `Idle`: 7.5 ms interval (subrate 1). `Sleep`: 20 ms (subrate 30). `Dormant`: 200 ms (subrate 100). Re-applied on every change, also while asleep (#1390). |
| `split/ble/central.rs`, peer manager | Doesn't scan for peripherals while asleep. |
| `display/mod.rs` | Shows the sleep screen while asleep; renders only when that changes. |
| `input_device/pointing.rs` | `set_low_power(is_asleep())`; the PMW3610 driver skips a call that changes nothing. |
| `ble/battery_service.rs` | Holds the periodic battery report while asleep. |
| `ble/mod.rs`, `split/ble/peripheral.rs` | After an advertising timeout, `wait_for_typing()`. |
| `split/driver.rs`, `dongle/event.rs` | Send the state to the peripheral or dongle. |
| `host/rynk` | Reports `is_asleep()`; the wire format is unchanged. |

## Nodes that follow another node

A split peripheral and a dongle don't see the user's whole activity, so they take the state of the node that does.

- **Dongle:** the keyboard sends `DongleEvent::Sleep(SleepStateEvent)`, and the `Event` derive republishes it, as before. The dongle runs no sleep manager, so `current_sleep_state()` stays `Active` there; nothing on the dongle reads it. The state ignores whether the dongle's own host is listening.
- **Serial peripheral:** always linked. `split/peripheral.rs` passes each `SplitMessage::SleepState` to `follow_central()`, which sets it directly.
- **BLE peripheral:** the link can drop. `follow_central()` hands the central's state to `run_peripheral_sleep_manager()` through an internal `Signal`, and the manager switches between two phases.

```mermaid
stateDiagram-v2
    direction LR
    state "Local: own key and pointing events,<br/>Active, then Dormant after 5 s" as Local
    state "Following: the central's state" as Following
    [*] --> Local
    Local --> Following: CentralConnectedEvent connected
    Following --> Local: CentralConnectedEvent disconnected
```

*Figure 3: the two phases of a BLE split peripheral.*

- **Local:** the peripheral doesn't run `Keyboard`, so it counts its own `KeyboardEvent` and `PointingEvent`. It subscribes to them only in this phase, because an unread subscriber would stall the publishers. No host listens, so the state is `Active` for 5 s after local input, then `Dormant`.
- **Following:** a state that arrived before the link dropped is discarded; one that arrives while unlinked is kept for the next link.
- **Unlink:** losing the link isn't activity. The peripheral stays `Active` for 5 s if the central was `Active`, and goes `Dormant` at once otherwise.

## How the two issues are fixed

**#1390.** A host change moves the state between `Sleep` and `Dormant`, or `Idle` and `Dormant`, and the split link re-applies its parameters on every change. Test: `sleep::tests::host_change_while_paused_changes_the_state`.

```mermaid
sequenceDiagram
    participant H as Host
    participant M as Sleep manager
    participant L as Split link (central)
    Note over M,L: Sleep: 20 ms set
    H--xM: disconnects
    M->>L: Dormant
    Note over L: 200 ms set
    H->>M: reconnects
    M->>L: Sleep
    Note over L: 20 ms set
```

*Figure 4: a host change while asleep re-applies the link parameters without a wake-up.*

**#1439.** Neither advertising timeout touches the state any more. On both halves the state follows from activity and the host alone, and both wait for `Active` before advertising again. Test: `sleep::tests::peripheral_follows_the_central_while_linked`.

## Extending the concept

The levels form one scale, so an extension adds a level at either end, or an input to the manager. A consumer that doesn't care about a new level maps it like its neighbor.

- **`Fast`:** above `Active`, for a gaming toggle or a host request. It needs a third input, because neither activity nor the host can tell. It would map to faster split link and sensor settings.
- **`Off`:** system off after hours, with its own timeout. Waking is a reset, so wake sources (matrix, motion pin, VBUS) must be armed first. Entry is two-phase: the manager announces it, consumers prepare (display off, sensor down, storage flushed, peer informed), then the chip sleeps. See [Deep sleep](deep-sleep-concept.md).
- **System demand:** `require(level)` lets a task hold a minimum level or block sleep, for example during DFU or split link-up. It is a manager input, not a fake activity report.
- **Energy:** a battery level input could cap the state, for a battery save mode.
- **Sleeping sooner without a host:** a second user timeout. It is not the advertising timeout.
- **Module timers:** a module needing its own duration keeps it, for example a display that stays on in `Dormant` for a while.
- **Configurable rules and mappings:** the rules and each module's mapping are hard-coded. A module API following the processor traits could make them configurable.
- **Suspended host inference:** for hosts that never send HID suspend.
- **Upstream activity:** a peripheral sends a split message when its own activity would change the state, for example the first activity after a pause. The central takes the more active of the two.

## Changes from the previous sleep handling

### API

- `SleepStateEvent` carries a `SleepState` instead of a `bool`; use `is_asleep()` for the old meaning. `state::current_sleep_state()` moved to `sleep::current_sleep_state()`.
- `request_sleep()` is removed. Its callers, the advertising timeout and BLE HID suspend, are now handled as described above.
- `BleStatus` has a new `host_suspended` field, which changes the rynk wire format of `ConnectionStatus`. Protocol 0.3 is unreleased, so the snapshots are regenerated without a version bump.
- `SplitMessage::SleepState` carries a `SleepState`, and so does the `SleepStateEvent` in `DongleEvent::Sleep`. Both halves, and a keyboard and its dongle, need the same firmware.
- Internal subscriber budgets: `connection_status_change` +1 everywhere; `keyboard`, `pointing` and `central_connected` +1 on a BLE split; `sleep_state` +1 on BLE builds. The advertising wait's `keyboard` and `pointing` slots are removed.

### Behavior

When the display, the sensor and the split link sleep:

| Situation | Before, timeout set | Before, timeout 0 (default) | Now |
|---|---|---|---|
| Host listening, no keys | after the sleep timeout | never | after the sleep timeout (`Sleep`) |
| Host suspends | immediately | never | 5 s after the last key (`Dormant`) |
| No host | after 300 s advertising, or the timeout if shorter | never; a peripheral after 300 s | 5 s after the last key (`Dormant`) |

- **No host or a suspended host:** besides the table, the split link uses the 200 ms set and the central stops scanning for peripherals. A suspended host used the 20 ms set before.
- **Advertising wait:** it ends when the state is `Active`, not on any raw `KeyboardEvent` or `PointingEvent`. If the user was active in the last 5 s, advertising restarts at once. `NrfAdc` publishes a `PointingEvent` at least every 350 ms, so a joystick board used to end the wait almost at once. A trackball-only peripheral can now end it.
- **BLE peripheral:** unlinked, it sleeps 5 s after its own last input and wakes on its own keys or pointing; before, only its advertising timeout put it to sleep. Linked, it takes the central's full state, which adds one message when `Idle` starts and one when typing resumes.
- **Host resume:** `EXIT_SUSPEND` and the macOS CCCD write no longer wake the keyboard; they move it from `Dormant` to `Idle` or `Sleep`.

### Crutch

`report_activity()` at split link-up keeps service discovery on the awake parameters. It isn't user activity, and should become `require(level)`.

## Open questions and to-dos

- **Activity classification. Question for review.** Activity is decided at three call sites: `Keyboard` for every key event, `PointingProcessor` for every pointing event of its device, `JoystickProcessor` only for non-zero motion. The BLE peripheral's manager counts every `KeyboardEvent` and `PointingEvent`. Should the classification move to one place, configurable per source? Processors know which events reach the host; an event-level rule doesn't. Known consequences today:
  - A `PointingEvent` that no `PointingProcessor` handles neither restarts the idle timer nor ends the advertising wait.
  - `NrfAdc` publishes raw positions as relative axes, so on a BLE peripheral centered samples keep the local timer from expiring.
- **Battery notifications should follow the host, not the user.** The gate exists so a notification doesn't wake a sleeping host (#491, #1119). Today it uses `keyboard::LAST_KEY_TIMESTAMP`, a second, keys-only notion of activity, and retries after `max(30 min, 2 × sleep timeout)` (#1489). `BleStatus::host_suspended` now carries the real fact per profile: hold while suspended, send on resume. #1474 proposed that and was closed unmerged; the reason is a question for the maintainer.
- **State events backed by a `Watch`.** `SleepStateEvent`, `ConnectionStatusChangeEvent` and `BatteryStatusEvent` carry state, each as a pub/sub event plus a getter, so consumers must subscribe before reading. A `Watch` holds the latest value: `try_get()` replaces the getter and nothing lags. `#[event]` only generates channel and pub/sub backends; a newtype that implements `SubscribableEvent` and marks the current value as seen on creation would keep pub/sub semantics. Receivers stay a fixed count, and quick transitions can collapse. Change all three together.
- **Peripheral activity reaches the central twice:** the BLE central reports activity for every peripheral `Key` or `Pointing` message, and `Keyboard` counts the forwarded keys again. On a serial split, peripheral pointing may not count. Upstream activity would fix both.
- **Explicit activity on a peripheral is lost:** `report_activity()` only feeds the manager of a unibody keyboard or central. On a peripheral or dongle nothing forwards it; upstream had the same gap. Upstream activity would fix it, with a wire format change.
- **The extensions above:** `Fast`, `Off`, `require(level)` (also replacing the link-up crutch), energy, configurable rules, suspended host inference.
- **`Sleep` in unit tests:** test builds have a sleep timeout of 0, so no unit test reaches `Sleep`.
- **Hardware:** nothing is tested on hardware yet, including the #1390 current measurement.
