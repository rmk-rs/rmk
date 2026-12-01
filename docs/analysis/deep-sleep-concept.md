# Deep sleep

This concept adds deep sleep on top of the [sleep state](sleep-state-concept.md). After a long time without activity, the keyboard drops its radio links and waits for a key press with the least power the chip allows. It is a concept only. Nothing here is implemented yet.

## Why

In `Sleep` and `Dormant` the keyboard keeps its links. #1390 measured a sleeping nice!nano split central at 45 µA to 60 µA, and almost all of that is the split link and the host link. The chip itself needs a few µA while idle. A keyboard left in a bag over a weekend, or with a connected laptop overnight, spends its battery on links that nobody uses.

What deep sleep saves, on an nRF52840:

| What runs | Current, rounded | Source |
|---|---|---|
| Host and split link, `Dormant` set | 45 µA to 60 µA | #1390, whole board |
| No links, CPU waits for an interrupt (System ON) | about 3 µA | datasheet, RTC running, RAM kept |
| System OFF | about 0.4 µA | datasheet, no RAM kept |

Most of the saving comes from dropping the links. System OFF saves about 2 µA more than waiting in System ON. That ranks the work: drop the links first, turn the chip off later.

## The concept

Deep sleep is a fifth level, `Off`, below `Dormant`. The sleep manager stays its only writer, and the rules from the sleep state concept stay as they are.

| Level | When | What it allows |
|---|---|---|
| `Active` | Activity less than 5 s ago | Nothing |
| `Idle` | Paused, a host is listening | Savings the user doesn't notice |
| `Sleep` | Past the sleep timeout, a host is listening | Savings that are cheap to undo |
| `Dormant` | Paused, no host is listening | The deepest savings that keep the links |
| **`Off`** | **Past the off timeout, with or without a host** | **No links. Only the wake sources stay armed.** |

```rust
update(if elapsed < idle {
    SleepState::Active
} else if off_timeout.is_some_and(|t| elapsed >= t) {
    SleepState::Off
} else if !host_listening {
    SleepState::Dormant
} else if sleep_timeout.is_some_and(|t| elapsed >= t) {
    SleepState::Sleep
} else {
    SleepState::Idle
});
```

- **The off timeout** is a new `[rmk]` setting, `off_timeout_seconds`. `0`, the default, disables `Off`, so nothing changes for existing keyboards. It ignores the host, because the point is to drop a link that is still connected.
- **`is_asleep()`** stays true for `Sleep`, `Dormant` and `Off`. A consumer that doesn't care about `Off` maps it like `Dormant`.
- **Only activity leaves `Off`.** A host that connects can't reach a keyboard whose radio is off, so a host change does nothing in `Off`.

### Two backends

What `Off` does to the chip is a backend choice. Both drop the links the same way, so the level and its consumers don't change between them.

| | Standby | System OFF |
|---|---|---|
| Chip | Stays on and waits for an interrupt, as in `Dormant` | Turned off |
| Wake | The async matrix sees a key, the state goes `Active` | Reset; the firmware boots |
| RAM | Kept: layers, caps word, one-shot state survive | Lost; the keymap reloads from flash |
| Abort | Activity during entry simply returns to `Active` | Must abort before the last step |
| Extra saving | none | about 2 µA on nRF52 |
| Chips | All, with `async_matrix` | nRF52 first, ESP32 later |

Standby comes first. It is portable, it can't brick a board that has no armed wake source, and it already gets almost all the saving. System OFF follows for nRF52, where arming the wake sources costs nothing (see below).

Without `async_matrix` the matrix scans continuously, so `Off` saves little in Standby and System OFF has no wake source. `Off` requires `async_matrix`, and `rmk-config` should reject an off timeout without it.

## Entering Off

Entry is in two phases. The manager announces `Off`, the consumers drop their links and finish their work, then the backend turns the chip off.

```mermaid
sequenceDiagram
    participant M as Sleep manager
    participant B as BLE host
    participant S as Split central
    participant F as Storage
    participant O as Off backend
    M->>B: Off
    M->>S: Off
    M->>F: Off
    B->>B: disconnect, stop advertising
    S->>S: send Off to peripherals, disconnect, stop scanning
    F->>F: drain pending writes
    B-->>O: ready
    S-->>O: ready
    F-->>O: ready
    Note over O: Standby: wait for activity<br/>System OFF: check wake sources, power off
```

*Figure 1: two-phase entry. The backend waits until every participant is ready.*

- **Participants** are a fixed set known at build time: BLE host, split central or peripheral, storage, and DFU. Each owns one bit in a `Watch<u8>`. It sets the bit when it is ready and clears it when it isn't. This is the `require(level)` from the sleep state concept, shaped as a bit per participant, so no task needs to count holders.
- **DFU blocks `Off`** by keeping its bit clear while an update runs. Storage keeps its bit clear while the flash channel has work. The link-up crutch, `report_activity()` at split link-up, can move to the same mechanism.
- **A bound:** if a participant isn't ready after 2 s, the backend logs it and goes ahead. A stuck task must not keep the battery draining.
- **Activity during entry** makes the state `Active` again. In Standby, the consumers reconnect as they would after a link loss. System OFF checks the state one last time with interrupts disabled, right before it powers off.

## Consumers

| Module | In `Off` |
|---|---|
| `ble/mod.rs`, host | Disconnects the host with *remote user terminated*, then waits with `wait_for_typing()` before advertising again. The host sees the keyboard leave at once, instead of after the supervision timeout. |
| `split/ble/central.rs` | Sends `SplitMessage::SleepState(Off)`, then disconnects every peripheral and stops scanning until `Active`. |
| `split/ble/peripheral.rs` | Goes `Off` when the central says so or the central disconnects for that reason. Waits for its own key before it advertises. |
| `split/peripheral.rs`, serial | Follows the central into `Off`. The serial link draws no radio power, so this only matters for System OFF. |
| `display/mod.rs` | Turns the panel off, not only the sleep screen. |
| `input_device/pmw3610.rs` and other sensors | Shut down, or stay in their lowest motion-detect mode when the motion pin is a wake source. |
| `storage` | Drains `FLASH_CHANNEL` and finishes the write in progress. |
| `dongle` | The keyboard's link to the dongle drops. The dongle runs on host power and never goes `Off`. |

A board with powered extras, such as LEDs behind a load switch, handles `SleepStateEvent` in its own processor, as it does for `Sleep` today.

## Split keyboards

The central owns the off timeout, because it sees all activity. A peripheral goes `Off` when the central tells it to.

### Waking

Once both halves are `Off`, both radios are silent. A key on one half wakes only that half:

- **A key on the central** wakes it. It reconnects to the host and scans for the peripheral, but the peripheral is off and silent.
- **A key on the peripheral** wakes it. It advertises, but the central's radio is off.

So a key press on each half brings the whole keyboard back. RMK already behaves like this once a peripheral stops advertising after its 5 minute timeout, and the [low power docs](../docs/main/docs/features/low_power.md) describe it. A woken half goes `Off` again on its own after a short unlinked timeout, so a single key press on one half doesn't leave it advertising for 5 minutes.

**A question for review:** keep the split link in `Off` and drop only the host. The central keeps the peripheral linked at the slowest parameters it can, for example a 1 s interval, and uses Standby. A key on either half then wakes the whole keyboard within about a second. It costs a few µA and rules out System OFF on split keyboards. Measure it before deciding. It could be a per-keyboard option.

### The state sent at link-up

The central sends its state when a split session starts (`split/driver.rs`). A peripheral woken by its own key links up and is told `Dormant`, before its forwarded key reaches the central and makes it `Active`. For a short time the peripheral is `Dormant` while the user types on it. With `Off`, a peripheral that links up while the central is entering `Off` could even be sent back to `Off` right after it woke.

A comment on #1529 proposes that a peripheral ignore the first state after it wakes. That drops a correct `Off` as well. Instead, the follower keeps counting its own input while linked, and takes **the more active of the two**: the central's state, and `Active` for 5 s after its own last input. The central learns of the input from the forwarded key, as it does today. This needs no wire change. The peripheral keeps its `KeyboardEvent` and `PointingEvent` subscriptions in the following phase too. This is the *upstream activity* to-do of the sleep state concept, done on the peripheral side.

## System OFF backend

### nRF52

The async matrix already arms the wake sources. While no key is pressed, `wait_for_key()` drives the outputs high and awaits `wait_for_high()` on every input. In embassy-nrf, that future sets the pin's `SENSE` field while it is pending and clears it on drop. In System OFF, a pin whose `SENSE` matches its level wakes the chip, and GPIO outputs keep their level. So entering System OFF while the matrix task is parked in `wait_for_key()` is enough: a key press wakes the chip.

The same holds for other inputs that wait on a pin: `direct_pin` and `hc595_matrix` matrices, the rotary encoder, and a pointing sensor's motion pin. The bidirectional matrix's `wait_for_key()` is empty, so it has no wake source.

On nRF52840, plugging in USB also wakes the chip from System OFF.

The backend:

1. Wait for all participants (see [Entering Off](#entering-off)). The links are down and the SoftDevice Controller is idle.
2. Disable interrupts, and check the state is still `Off`.
3. Read `PIN_CNF` of every GPIO port. If no pin has `SENSE` set, give up and stay in Standby. Only the reset button could wake a chip without one.
4. Write `POWER.SYSTEMOFF`. `embassy_nrf::power::set_system_off()` only covers the nRF52840, so RMK writes the register through the PAC on nRF52832 and nRF52833 too.

At boot, `embassy_nrf::reset::read_reasons()` reports a wake from System OFF. The manager already counts its start as activity, so nothing else is needed. With a debugger attached, nRF52 only emulates System OFF, which matters for testing.

### ESP32

esp-hal enters deep sleep with `Rtc::sleep_deep()` and wakes from it through a reset. Its wake sources must be configured explicitly, and only RTC or LP capable pins can wake the chip. The matrix owns its pins through `embedded-hal` traits, so RMK can't reach the raw pins. The keyboard passes its wake pins to the backend instead: in Rust, as an argument; in `keyboard.toml`, the macro can take them from the matrix pins and reject pins that can't wake the chip. ESP32 support follows once nRF52 works.

### RP2040 and STM32

Not planned. These boards mostly run on USB power. The RP2040 dormant mode keeps RAM and continues execution, so it would be a Standby variant rather than System OFF.

## The key that wakes the keyboard

In Standby, the waking key is scanned as usual, and the report waits until the host reconnects.

In System OFF, the chip boots first. The key is usually still held when scanning starts, so the matrix reports it pressed. Whether its report reaches the host depends on what RMK does with reports while no host is connected. Hold-tap and combos see a key that was pressed before the boot. Both need checking on hardware.

## Wire and API changes

- `SleepState` gets `Off` as its last variant. Postcard encodes the variant index, so appending keeps the existing indices. A split peripheral or dongle on older firmware rejects `Off`, so both halves still need the same firmware.
- `is_asleep()` includes `Off`.
- New setting `off_timeout_seconds` in `[rmk]`, default `0`.
- A participant API for the two-phase entry. It is internal at first.
- rynk reports `is_asleep()` as before. Nothing can query an `Off` keyboard, so `Off` needs no wire value there.

## Plan

Each step is one PR:

1. **Follower takes the more active state.** Fixes the link-up issue on its own, before `Off` exists.
2. **`Off` with the Standby backend.** The level, the off timeout, the participants, and the consumers above. Split halves wake independently.
3. **System OFF on nRF52.** The backend, the `SENSE` check, the wake reason at boot.
4. **Split link kept in `Off`**, if measurements favor it.
5. **ESP32 deep sleep**, with explicit wake pins.

## Open questions

- **Keep the split link in `Off`?** See [Waking](#waking). It needs current measurements on hardware.
- **Off timeout default.** `0` keeps today's behavior. A keyboard that turns its radio off after an hour would save a lot by default, but it also changes how a host wakes: a suspended host that the keyboard has disconnected from can't be woken by a key press over BLE.
- **Reports while no host is connected.** What happens to the waking key in System OFF (see [The key that wakes the keyboard](#the-key-that-wakes-the-keyboard)).
- **Entry bound.** Is 2 s right for a flash write plus a BLE disconnect?
- **Wake sources outside the matrix.** Should the pointing sensor's motion pin wake the keyboard, or should only keys? A trackball that is bumped wakes the whole keyboard.
- **Hardware.** None of the currents above are measured with this design yet. Measure Standby and System OFF on a nice!nano split before choosing defaults.
