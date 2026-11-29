# Power state

RMK decides how much power a node may save from one value, the power state. It replaces the single sleep `bool` that RMK used before. The code is in `rmk/src/power/`.

## Why

"Sleep" used to be one `bool` owned by `rmk/src/sleep.rs`. Most consumers needed more than that, so each one rebuilt its own view from the bool plus other globals, such as `active_transport()` and the BLE state. The behavior ended up spread across modules, and every module interpreted the raw facts itself. Two bugs came from that:

- **#1390:** the split central picked its link parameters from `active_transport()` once, when the keyboard went to sleep. A host that disconnected or reconnected during sleep changed nothing.
- **#1439:** on the central, an advertising timeout went through `request_sleep()`, which did nothing when the idle timeout was 0, the default. On the peripheral, the same timeout published sleep directly and always applied.

## The concept

Each node has one power manager, and it is the only writer of the power state. The manager turns raw facts into two values:

- **User mode:** how much latency the user tolerates. It depends on activity only.
- **Uplink:** what the node can deliver to the next hop. It depends on the active link only.

A third value, the **latency**, is derived from the two: a module never needs to be faster than the user tolerates, or faster than a report can be delivered anyway. Every change is published as one snapshot, `PowerStateEvent`. Modules map the snapshot to their own behavior instead of interpreting link state or timers themselves.

```mermaid
flowchart LR
    subgraph facts["Facts"]
        act["Activity<br/>report_activity(): keys, pointing,<br/>joystick motion, peripheral input"]
        conn["ConnectionStatus<br/>active transport, USB suspend,<br/>BLE host_suspended"]
    end
    subgraph manager["Power manager: the only writer"]
        thr["Thresholds<br/>idle, away"]
        user["UserMode<br/>what the user tolerates"]
        uplink["Uplink<br/>what the node can deliver"]
        thr --> user
    end
    act --> user
    conn --> uplink
    user --> state(["PowerState<br/>user, uplink<br/>latency() derived"])
    uplink --> state
    state --> ev(["PowerStateEvent<br/>on every change"])
    ev --> link["Split link parameters"]
    ev --> disp["Display"]
    ev --> point["Pointing sensor"]
    ev --> batt["Battery service"]
    ev --> rynk["rynk host topics"]
    ev --> fwd["Followers<br/>split peripheral, dongle"]
```

*Figure 1: the manager turns facts into the power state, and every consumer reacts to the snapshot.*

```rust
pub struct PowerState {
    pub user: UserMode,     // Typing | Idle | Away | Absent
    pub uplink: Uplink,     // Live | HostAsleep | Unlinked
}

impl PowerState {
    // Fast | Standard | Relaxed | Lazy | Unbounded, derived from the two fields
    pub fn latency(&self) -> Latency;
}
```

The user mode is stored, not derived from a last-activity time on read. A follower (split peripheral, dongle) hears from the central only when the mode or uplink changes. A follower that derived the mode itself would go Idle and then Away while the user is still typing on the central. No consumer needs the time of the last activity, so the state doesn't carry it, and a message on the wire is two bytes.

### User mode: what the user tolerates

`UserMode` depends on activity only. A link that comes up isn't activity, and nothing the node does feeds back into it. The levels are ordered by how expensive it is to resume:

| Level | What the user does | Reductions it allows | Cost to resume |
|---|---|---|---|
| `Typing` | is typing | none | none |
| `Idle` | stopped briefly, still there | UX only, for example display or backlight | none: the first key is fast |
| `Away` | gone for minutes | reductions that are cheap to undo, for example a slower link | the first key is a bit slower |
| `Absent` | gone for hours | reductions that are expensive to undo | the first key may take seconds |

`Away` is what "sleeping" meant before: the reductions RMK makes today, such as a slower split link, the display off and the sensor in low power, are all cheap to undo. `Absent` is defined but not derived yet. It is not the same as "asleep without a host": that is `Away` combined with `Uplink::Unlinked`.

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Typing
    Typing --> Idle: 5 s without activity
    Idle --> Away: idle timeout
    Away --> Absent: absent timeout (not derived yet)
    Idle --> Typing: activity
    Away --> Typing: activity
    Absent --> Typing: activity
```

*Figure 2: user mode transitions. The timers count from the last activity, and any activity returns to `Typing`.*

- The idle timeout is `split_central_sleep_timeout_seconds`. Idle is clamped to it, so a timeout under 5 s goes from Typing straight to Away.
- With a timeout of 0 there is no timer into Away.
- Only activity and the timers change the user mode. A host that suspends or resumes changes the uplink instead.
- An advertising timeout doesn't change the user mode. That is the #1439 fix.
- The manager publishes nothing while the user keeps typing. Activity only restarts its timer.

### Uplink: what the node can deliver

`Uplink` describes the link to the next hop, and only the active link counts.

| Node | `Live` | `HostAsleep` | `Unlinked` |
|---|---|---|---|
| Unibody or central | `decide_active()` is a transport | the active transport is USB and USB is `Suspended`, or BLE and the selected profile's host sent HID `SUSPEND` | `decide_active()` is `None` |
| Linked split peripheral | the central's uplink | the central's uplink | the central's uplink |
| Unlinked BLE split peripheral | — | — | always |

A suspended host stays routable, so it is `HostAsleep`, not `Unlinked`.

Each profile's `BleStatus` carries `host_suspended`, because each profile can hold its own host link. HID `SUSPEND` sets it, and `EXIT_SUSPEND` and the macOS CCCD write clear it (`state::set_ble_host_suspended(profile, suspended)`). It is only set while the profile is `Connected`, and leaving `Connected` clears it, so a new connection starts with the host awake. The power manager reads the selected profile's flag.

Routing ignores the flag, as it ignores USB suspend: a HID-suspended BLE host still receives reports. The two suspends sit at different layers, though. USB suspend is a bus state that the USB writer acts on, by sending a remote wakeup instead of the report. BLE HID suspend is a host hint that only the power model uses.

### Latency: what the report path runs at

`Latency` is derived from the user mode and the uplink, and the mapping is hard-coded:

| `UserMode` | `Live` | `HostAsleep` | `Unlinked` |
|---|---|---|---|
| `Typing`, `Idle` | `Standard` | `Relaxed` | `Standard` |
| `Away`, `Absent` | `Relaxed` | `Relaxed` | `Lazy` |

A suspended host caps the latency anyway, so it relaxes the link even while the user types. `Fast`, for a high-frequency mode, and `Unbounded`, for "nothing will be delivered", are defined but not derived yet.

The split central is the one module that maps the latency to hardware today:

```mermaid
flowchart LR
    fast["Latency::Fast<br/>(not derived yet)"] -.-> awake
    std["Latency::Standard"] --> awake["awake set"]
    rel["Latency::Relaxed"] --> conn["connected sleep set"]
    lazy["Latency::Lazy"] --> nohost["no-host sleep set"]
    unb["Latency::Unbounded<br/>(not derived yet)"] -.-> nohost
```

*Figure 3: how the split central maps the latency to its three link parameter sets.*

Which set applies depends on the `subrating` feature (`split/ble/central.rs`):

| Set | Without `subrating`: connection parameters | With `subrating`: subrate request on the 7.5 ms link |
|---|---|---|
| awake | 7.5 ms interval, max latency 30, 6 s timeout | subrate 1, max latency 30, 6 s timeout |
| connected sleep | 20 ms interval, max latency 200, 15 s timeout | subrate 30, max latency 7, continuation 2, 15 s timeout |
| no-host sleep | 200 ms interval, max latency 20, 15 s timeout | subrate 100, max latency 1, continuation 2, 15 s timeout |

## The manager

A unibody keyboard or split central runs `power::run_power_manager(Thresholds::from_config())`, started by `Keyboard::run`. It waits on three inputs:

- **Activity:** an `embassy_sync::watch::Watch` that holds the instant of the last activity. `report_activity()` writes it. The callers are `Keyboard` for every key event, `PointingProcessor` for motion of its device, `JoystickProcessor` for non-zero cursor motion, and the BLE split central for peripheral input.
- **Connection status:** `ConnectionStatusChangeEvent`. On each event the manager re-reads the full `ConnectionStatus`, so a lagging subscriber only skips to the newest state. Its subscriber slot is an always-on entry in `subscriber_default.toml`, so a `subs` override in `keyboard.toml` doesn't remove it.
- **The next threshold:** a timer at the time the user mode changes next without new activity.

```mermaid
flowchart TD
    wake(["Wake: activity, connection change, or threshold timer"]) --> read["Re-read every input"]
    read --> mode["UserMode from the time since the last activity"]
    read --> up["Uplink from the active link"]
    mode --> upd["update(PowerState)"]
    up --> upd
    upd -->|changed| pub["Publish PowerStateEvent"]
    upd -->|unchanged| wait
    pub --> wait["Wait for the next input or threshold"]
    wait --> wake
```

*Figure 4: the manager loop. Every wake-up re-reads all inputs, so it doesn't matter which one fired.*

Activity carries its own instant, so a timer racing it can't cause a spurious transition. When no threshold is left, the timer waits on `Instant::MAX`, which never fires.

`Thresholds` is a parameter so that tests can use short timeouts. Test builds have a timeout of 0, which never reaches Away.

## Events

- **One snapshot per change.** `PowerStateEvent(PowerState)` is published whenever a field changes. A module never sees half of an update, so two events can't race in a `select`.
- **A getter for late subscribers.** `power::current_power_state()` returns the current state. Subscribe first, then read, so a change landing in between isn't lost.
- **Consumers filter what they care about.** A module that only reacts to sleeping compares `user.is_away()` and returns. That is cheap, and events only come at transitions.
- **Channel settings.** The event uses the existing `sleep_state` entry in `keyboard.toml`, so existing configurations keep working.

## Who reacts, and how

| Module | Reads | Behavior |
|---|---|---|
| `split/ble/central.rs`, link parameters | `latency()` | Re-applies its parameter set on every latency change (Figure 3), also while asleep. This is the #1390 fix. |
| `split/ble/central.rs`, peer manager | `user` | Doesn't scan for peripherals while Away. Waits on `PowerStateEvent` instead of polling every second. |
| `display/mod.rs` | `user` | `ctx.sleeping = user.is_away()`, and renders only when that changes. |
| `input_device/pointing.rs` | `user` | Calls `set_low_power(user.is_away())` on every power state change; the PMW3610 driver skips the SPI write when nothing changed. Applies the current state when init finishes, so a change during init isn't lost. |
| `ble/battery_service.rs` | `user` | Holds the periodic battery report while Away. The 60 s key window is unchanged. |
| `ble/mod.rs`, `split/ble/peripheral.rs` | `user` | After an advertising timeout, wait with `power::wait_for_typing()` before advertising again. It returns at once if the user is typing, and otherwise waits for the next change to `Typing`. |
| `split/driver.rs` | all | Sends the `PowerState` as `SplitMessage::PowerState` at session start and on every change. |
| `dongle/event.rs` | all | Sends the `PowerState` as `DongleEvent::PowerState` on every change. |
| `host/rynk` | `user` | The sleep topic and `GetSleepState` report `sleeping`. The wire format is unchanged. |

## Nodes that follow another node

A split peripheral and a dongle don't see the user's whole activity, so they take the power state from the node that does.

### Split peripheral

While linked, a peripheral takes the central's whole power state. The central decides because it sees activity on both halves. `split/driver.rs` sends the state, and the peripheral takes it with `power::peripheral::follow_central()`. Whether the peripheral needs its own manager depends on whether its link can drop:

- **Serial:** the peripheral is powered over the cable, so it is always linked. It runs no manager, and `follow_central()` is the only writer of its `PowerState`.
- **BLE:** the link can drop, so the peripheral runs `power::peripheral::ble::run_peripheral_power_manager()`. It switches between two phases on `CentralConnectedEvent`.

```mermaid
stateDiagram-v2
    direction LR
    state "Local: own key and pointing events,<br/>own thresholds, uplink Unlinked" as Local
    state "Following: the central's PowerState<br/>as it arrives" as Following
    [*] --> Local
    Local --> Following: CentralConnectedEvent connected
    Following --> Local: CentralConnectedEvent disconnected
```

*Figure 5: the two phases of a BLE split peripheral's manager.*

- **Local:** the peripheral doesn't run `Keyboard`, so it counts its own `KeyboardEvent` and `PointingEvent` as activity. It subscribes to them only in this phase, because a subscriber nobody reads would stall the publishers once its queue fills. It doesn't use the activity Watch, so `report_activity()` has no effect on a BLE peripheral.
- **Following:** a state that arrived before the link dropped is discarded, and one that arrives while unlinked belongs to the next link, so it is kept.
- **Losing the link isn't activity.** The central changes mode when its user crosses a threshold, so while following, each mode change sets the local timer start to `now − threshold(mode)`: 0 for Typing, the idle threshold for Idle, the away threshold for Away. The local phase continues from there. A sleeping peripheral stays asleep until a key or pointing event, and an idle one goes Away when the central would have.

```mermaid
sequenceDiagram
    participant C as Central manager
    participant D as split/driver.rs
    participant P as Peripheral split code
    participant PM as BLE peripheral manager
    C->>D: PowerStateEvent (Idle)
    D->>P: SplitMessage::PowerState
    P->>PM: follow_central(state)
    Note over PM: timer start = now − idle threshold
    PM-->>P: PowerStateEvent (Idle)
    Note over P: display and sensor react locally
    P->>PM: CentralConnectedEvent (disconnected)
    Note over PM: Local: Away when the central would have gone Away
```

*Figure 6: a BLE split peripheral follows the central and hands its timer over when the link drops.*

### Dongle

The dongle has no manager. It takes the keyboard's user mode from `DongleEvent::PowerState` through `power::mirror_keyboard()`, which is the only writer of its power state. It doesn't take the keyboard's uplink: that is the keyboard's link to the dongle, not the dongle's own host.

## How the two issues are fixed

### #1390: the link follows the host while asleep

```mermaid
sequenceDiagram
    participant H as BLE host
    participant S as state::update_status
    participant M as Power manager
    participant L as Split link (central)
    Note over M: Away, Uplink Live → Latency Relaxed
    L->>L: connected sleep set
    H--xS: host disconnects
    S->>M: ConnectionStatusChangeEvent
    M->>M: Uplink Unlinked → Latency Lazy
    M->>L: PowerStateEvent
    L->>L: no-host sleep set
    H->>S: host reconnects
    S->>M: ConnectionStatusChangeEvent
    M->>L: PowerStateEvent (Relaxed)
    L->>L: connected sleep set
```

*Figure 7: a host change while asleep re-applies the link parameters, without a wake-up.*

The test `power::tests::uplink_change_while_asleep_updates_the_latency` covers the latency change.

### #1439: the advertising timeout is the same on both halves

Before, the central's advertising timeout requested sleep, which a timeout of 0 ignored, and the peripheral's timeout published sleep directly. Now neither timeout touches the power state. On both halves the user mode follows from activity and the timers alone, so both halves behave the same.

```mermaid
sequenceDiagram
    participant B as BLE advertising (central or peripheral)
    participant M as Power manager on that half
    B->>B: advertising timeout: stop advertising
    B->>M: wait_for_typing()
    Note over M: unchanged: Away only when the idle timer expires
    M->>M: idle timeout → Away (never with timeout 0)
    M-->>B: user mode Typing: advertise again
```

*Figure 8: an advertising timeout leaves the power state alone on both halves.*

The test `power::peripheral::tests::peripheral_follows_the_central_while_linked` covers the peripheral's local timer.

## Extending the concept

The model has room for more levels on both axes. Each extension below adds an input or a derived value, and the consumers keep reacting to the same snapshot.

- **`Absent` and deep sleep.** `Absent` would get its own timeout after `Away`. It allows reductions that are expensive to undo, such as switching off the radio or entering the chip's deepest sleep. Deep sleep is different from the levels today: waking from it is a reset, so the wake sources (matrix, pointing motion pin, VBUS) must be armed before entry. Entry becomes a two-phase step: the manager announces it, the consumers prepare (display off, sensor shut down, storage flushed, split peer informed), and only then does the chip sleep.
- **A high-frequency mode.** A gaming or high-polling profile would derive `Latency::Fast`, for example while `Typing` and `Live`. The split link and the pointing sensor would map `Fast` to faster settings.
- **Configurable mappings.** The latency table and each module's mapping are hard-coded. A configuration could set them per module. The module API should follow from the processor traits, so that a module declares what it maps instead of reading the state ad hoc.
- **System demand.** `require(level)` would let a task hold a minimum latency or block sleep, for example during DFU. It is an input to the manager next to activity, not a fake activity report.
- **Energy.** A battery level input could cap the power state, for example a battery save mode below a threshold.
- **`HostAsleep` inference.** Hosts that never send HID suspend could be inferred as asleep from the user mode.
- **Upstream user mode.** A BLE split peripheral could send its own user mode to the central on each change, and the central would take the more active of the two. That is one split message per transition instead of one activity report per event.

## Changes from the previous sleep handling

### API

- The `rmk::sleep` module is now `rmk::power`. `report_activity()` keeps its name. `request_sleep()` is removed: its only caller was BLE HID suspend, which is now an uplink fact.
- `SleepStateEvent(bool)` is replaced by `PowerStateEvent(PowerState)`. A consumer that used `event.0` now uses `event.user.is_away()`.
- `BleStatus` has a new `host_suspended` field. It changes the rynk wire format of `ConnectionStatus`. Protocol 0.3 is unreleased, so the snapshots are regenerated without a version bump.
- `SplitMessage::SleepState(bool)` is replaced by `SplitMessage::PowerState(PowerState)`, and `DongleEvent::Sleep(bool)` by `DongleEvent::PowerState(PowerState)`. Both change the wire format, so both halves, and a keyboard and its dongle, need the same firmware.
- The `sleep_state` event settings in `keyboard.toml` keep their name.
- Internal subscriber budgets:
  - `connection_status_change` +1 on every keyboard, for the power manager;
  - `keyboard`, `pointing` and `central_connected` +1 each on a BLE split, for the peripheral manager;
  - `sleep_state` +1 on every BLE build, for `wait_for_typing()`;
  - `sleep_state` +1 on a BLE split central, for the peer manager's wait.

  The advertising wait's temporary `keyboard` and `pointing` slots are removed.

### Behavior

- **Advertising timeout:** it no longer puts either half to sleep. With a timeout of 0, neither half sleeps after an advertising timeout; before, the peripheral did.
- **Advertising wait after a timeout:** it ends when the user mode is `Typing`, instead of on any raw `KeyboardEvent` or `PointingEvent`. If the user was active in the last 5 s when advertising times out, advertising restarts at once. `NrfAdc` publishes a `PointingEvent` on every scan, at least every 350 ms in light sleep, so before this a joystick board ended the wait almost at once. A `PointingEvent` that no `PointingProcessor` handles no longer ends the wait. Because the peripheral manager counts pointing as activity, a trackball-only peripheral can now end its wait.
- **Unlinked BLE peripheral:** it sleeps after the idle timeout without local activity, and wakes on its own keys or pointing. Before, only its advertising timeout put it to sleep, and only a key woke it.
- **BLE peripheral after unlink:** its local timer continues from the central's last activity, taken from the central's last mode change. Before, a peripheral whose last local key was long ago could go to sleep right after the link dropped, and one that was just used stayed awake.
- **Linked split peripheral:** it takes the central's full state, including `Idle`, the uplink and the latency, instead of only "sleeping or not". The central sends a message on every change, so a pause in typing adds one message when Idle starts and one when typing resumes.
- **#1390:** a host change while asleep re-applies the split link parameters.
- **Host suspend:** it no longer puts the keyboard to sleep; the user mode follows activity and the timers only. The split link still drops to connected sleep at once, because `HostAsleep` maps to `Relaxed`. This now also applies to a suspended USB host, which before changed nothing. A timeout of 0 no longer matters for it.
- **Host resume:** `EXIT_SUSPEND` and the macOS CCCD write no longer wake the keyboard. The display stays off until a key is pressed. While the user types to wake a suspended host, the split link stays relaxed until the host resumes.

### Crutches

These keep the previous behavior where an input isn't modelled yet. Each is meant to go away.

| Call | Where | Why it is a crutch |
|---|---|---|
| `report_activity()` | split link-up, for service discovery | It isn't user activity. Link-up should become a hold, through `require(level)`. |

## Open questions and to-dos

- **Activity classification. Question for review.** Which inputs count as activity is decided at three call sites: `Keyboard` for every key event, `PointingProcessor` for every pointing event of its device, and `JoystickProcessor` only for non-zero cursor motion. The BLE split peripheral's manager instead counts every `KeyboardEvent` and `PointingEvent`. Should the power manager track activity at the event level for every source, or should the processors keep deciding it? The processors know which events actually reach the host, because `Keyboard` doesn't report every event it receives. Either way, the classification should end up in one place, with a configuration for which sources count. Known consequences of the current split:
  - A `PointingEvent` that no `PointingProcessor` handles, for example one consumed only by a custom processor, neither restarts the idle timeout nor ends the advertising wait.
  - The `NrfAdc` joystick publishes raw positions as relative axes, so a rule that looks only at the event can't tell a centered stick from a moved one. On a BLE split peripheral, centered samples keep the unlinked local timeout from expiring.
- **Battery notifications should follow the host, not the user.** The gate exists so that a notification doesn't wake a sleeping host (#491; maintainer reasoning in #1119). Today it holds reports until a key was pressed in the last 60 s, read from `keyboard::LAST_KEY_TIMESTAMP`: a second, keys-only notion of activity next to the power module's, with one receiver per host link. It retries after `max(30 min, 2 × idle timeout)` while the keyboard is awake (#1489). The fact it approximates is "this link's host is asleep", which `BleStatus::host_suspended` now carries per profile: hold while suspended, send the cached level on resume. Key activity would stay as the inference for hosts that never send HID suspend. #1474 proposed per-profile suspend and replay on resume and was closed unmerged; the reason is a question for the maintainer.
- **State events backed by a `Watch`.** `PowerStateEvent`, `ConnectionStatusChangeEvent` and `BatteryStatusEvent` carry state, not occurrences: each consumer wants only the latest value. Today each is a pub/sub event plus a separate snapshot getter (`current_power_state()`, `current_connection_status()`, `current_battery_status()`), so a consumer must subscribe before it reads the snapshot. A `Watch` holds the latest value itself: no queue to lag or block, `try_get()` replaces the getter, and a new receiver starts with the current value.
  - The event system already implements `EventPublisher` and `EventSubscriber` for `Watch` (`event/mod.rs`), but `#[event]` only generates channel and pub/sub backends. Processors would need a hand-written `SubscribableEvent` impl or a new macro option.
  - A newtype around the `Watch` can keep pub/sub semantics: it implements `SubscribableEvent`, and its subscriber marks the current value as seen when it is created (`try_changed()`), so `next_event()` waits for the next change like every other event.
  - Receivers are still a fixed count at compile time, and a consumer sees only the latest value, so quick transitions can collapse into no change.
  - Check all three together, so they keep one convention.
- **Peripheral activity reaches the central twice.** The BLE split central reports activity for every `Key` or `Pointing` message from a peripheral, and `Keyboard` counts the forwarded keys again. A serial split has no equivalent, so peripheral pointing there may not count. The upstream user mode under "Extending the concept" would replace both.
- **Link-up hold.** Replace the `report_activity()` crutch at split link-up with a hold.
- **Configuration and latency mappings.** Make the latency table and the per-module mappings configurable, with a module API that follows from the processor traits.
- **High-frequency mode.** Derive `Latency::Fast`.
- **Deep sleep, inhibitors, energy.** Deep sleep with armed wake sources, `require(level)` for system demand such as DFU, an energy input and a battery save mode.
- **`Absent`.** Derive it, with its own timeout.
- **`HostAsleep` inference.** Infer it from the user mode for hosts that never send HID suspend.
- **Configuration key.** Rename the `sleep_state` configuration key.
- **Hardware.** Nothing is tested on hardware yet, including the #1390 current measurement.
