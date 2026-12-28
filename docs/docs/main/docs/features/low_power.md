# Low Power

RMK supports low-power mode by utilizing the `Wait` trait in `embedded-hal-async`.

## Usage

By default, RMK uses a busy-loop for matrix scanning, which is not very power efficient. To enable the low-power mode, add the `async_matrix` feature to your `Cargo.toml`:

```toml {3}
rmk = { version = "0.9", features = [
    "nrf52840_ble",
    "async_matrix",
] }
```

If you're using nRF chips or RP2040, you're all set! Your keyboard is now running in low-power mode. The `async_matrix` feature enables interrupt-based input detection, and puts your microcontroller into sleep mode when no keys are being pressed.

For STM32, there are some limitations about EXTI (see [here](https://docs.embassy.dev/embassy-stm32/git/stm32g474pc/exti/struct.ExtiInput.html)):

> EXTI is not built into Input itself because it needs to take ownership of the corresponding EXTI channel, which is a limited resource.
>
> Pins PA5, PB5, PC5… all use EXTI channel 5, so you can’t use EXTI on, say, PA5 and PC5 at the same time.

There are a few more things that you need to do:

1. Enable the `exti` feature for your `embassy-stm32` dependency in `Cargo.toml`
2. Ensure that your input pins don't share the same EXTI channel
3. For configuration:
   - If you're using `keyboard.toml`, you are all set. The `#[rmk_keyboard]` macro will automatically check your `Cargo.toml` and handle it for you.
   - If you're using Rust code, you'll need to use `ExtiInput` for your input pins and bind the EXTI interrupts of those pins. EXTI0 to EXTI4 each have their own interrupt, EXTI5 to EXTI9 share `EXTI9_5`, and EXTI10 to EXTI15 share `EXTI15_10`:

```rust
use embassy_stm32::bind_interrupts;
use embassy_stm32::exti::{ExtiInput, InterruptHandler};
use embassy_stm32::gpio::Pull;
use embassy_stm32::interrupt::typelevel::{EXTI9_5, EXTI15_10};

bind_interrupts!(struct Irqs {
    EXTI9_5 => InterruptHandler<EXTI9_5>;
    EXTI15_10 => InterruptHandler<EXTI15_10>;
});

    let pd9 = ExtiInput::new(p.PD9, p.EXTI9, Pull::Down, Irqs);
    let pd8 = ExtiInput::new(p.PD8, p.EXTI8, Pull::Down, Irqs);
    let pb13 = ExtiInput::new(p.PB13, p.EXTI13, Pull::Down, Irqs);
    let pb12 = ExtiInput::new(p.PB12, p.EXTI12, Pull::Down, Irqs);
    let row_pins = [pd9, pd8, pb13, pb12];

    let mut matrix = Matrix::<_, _, _, ROW, COL, true>::new(row_pins, col_pins, debouncer);
```

If your firmware already has a `bind_interrupts!` block (for example, for USB), add the EXTI lines to that block instead of declaring a second `Irqs`.

## Idle sleep

Set `split_central_sleep_timeout_seconds` in the `[rmk]` section of `keyboard.toml` (default `0`, disabled) to put the keyboard to sleep after that many seconds without key or pointing activity. Despite the name, it applies to every keyboard, not only split centrals:

```toml
[rmk]
split_central_sleep_timeout_seconds = 600
```

When no host is listening, because the host is suspended or none is connected and BLE advertising has ended, the keyboard sleeps 5 seconds after the last key or pointing activity, or after the timeout if that is shorter. While it advertises, a host may connect any moment, so it counts as listening. A timeout of `0` only disables sleeping while a host is listening.

On a split keyboard, a peripheral follows the central's state while they are connected. While disconnected it has no host, so it sleeps as described above, counting from its own last key press or from the disconnect, whichever is later. Pointing input on the peripheral doesn't count, since pointing processors run on the central.

RMK publishes the keyboard's sleep state, an `rmk::event::SleepState`, as a `SleepStateEvent` whenever it changes, and `SleepStateEvent::current()` returns the current one (import `rmk::event::StateEvent`):

- `Active`: the user is typing.
- `Idle`: the user paused, and a host is listening.
- `Sleep`: the user is gone past the timeout, and a host is listening.
- `Dormant`: the user paused, and no host is listening.
- `Off`: the user is gone past the off timeout, and USB is unplugged. See [Radio off](#radio-off).

Display and other device handlers can check `is_sleeping()` to save power while no fast response is needed, or `match` on the state to choose how much to save in each one.

Key or pointing activity wakes the keyboard up. To do the same from your own code, call `rmk::sleep::report_activity()` on a unibody keyboard or split central. A peripheral or dongle takes its state from the central or keyboard, so the call has no effect there.

### BLE behavior

On BLE keyboards, sleep also holds battery level reports and on a split central switches the peripheral links to slower connection parameters. The central picks the slowest set while no host is listening: none is connected or advertised to, or the host suspended over USB or with the BLE HID suspend command, which a dongle also sends when its computer suspends. It switches sets when a host connects, disconnects, suspends or resumes while the keyboard is asleep.

A sleeping split central keeps its radio idle rather than scanning, so a peripheral link that drops gets a single reconnect attempt. If that attempt fails, the central keeps the peripheral's address: press a key on the central half while the peripheral is still advertising (about five minutes) and the halves relink instead of rediscovering each other. After that the peripheral stops advertising too, so it takes a key press on each half to bring the link back.

Two related behaviors are always on:

- When BLE advertising times out without a connection (after 5 minutes), the keyboard sleeps and waits for the next key press or pointing motion before it advertises again. If you used the keyboard in the last few seconds, it advertises again right away.
- `NrfAdc` takes a `light_sleep` interval as its last argument. When the analog inputs have been idle for more than 1.2 seconds, the ADC polls at that interval instead of `polling_interval`. A joystick configured in `keyboard.toml` uses 350ms.

### Radio off

Set `off_timeout_seconds` in the `[rmk]` section of `keyboard.toml` (default `0`, disabled) to turn the radio off after that many seconds without key or pointing activity while USB is unplugged. A held key defers it until the key is released:

```toml
[rmk]
off_timeout_seconds = 1800
```

In `Off`, the keyboard drops its host links and stops advertising, and a split central drops its peripheral links once the peripherals have received the state. A key press or pointing motion wakes the keyboard, and so does plugging in USB. The keyboard then advertises again as after an advertising timeout.

On a split keyboard, each half leaves `Off` on its own:

- The peripheral goes `Off` with the central, or by its own timeout while unlinked. It can't detect USB power, so it counts as unplugged.
- Only a key press on the peripheral half wakes the peripheral; pointing input does not.
- A peripheral key can't wake the central, whose radio is off, so it takes a key press on each half to bring the link back. After waking, the peripheral looks for the central for 30 seconds.

### System off (nRF52)

Set `system_off = true` next to `off_timeout_seconds` to power the chip itself off once the keyboard is `Off`. It needs `off_timeout_seconds > 0` and the `async_matrix` feature, and works on nRF52 chips only:

```toml
[rmk]
off_timeout_seconds = 1800
system_off = true
```

Firmware written with the Rust API reads these settings from the `keyboard.toml` that `KEYBOARD_TOML_PATH` in `.cargo/config.toml` points to. A file with only the `[rmk]` section above is enough.

A key press wakes the chip by resetting it, so the firmware starts over: stored settings such as the default layer and BLE profile stay, while toggled layers and other runtime state are lost.

The chip powers off only once every part is ready for it. Until then the keyboard stays `Off` with the chip on. These parts keep it on:

- USB on a split peripheral, while plugged in. A keyboard or central on USB power never goes `Off`.
- Flash writes, including firmware updates, until they finish.
- BLE links, until they are down.
- `BidirectionalMatrix` and `Hc595Matrix`, which can't arm their pins to wake the chip.
- Pointing sensors (PMW3610, PMW33xx), IQS5xx trackpads, and LED indicator processors, which RMK doesn't switch off yet.

A part that never lets the chip power off logs `system_off disabled: <part> keeps the chip on` at startup.

`system_off` can't be used with the `display` feature or on a serial split keyboard.

A custom matrix must keep the chip on except while its pins are armed to wake it, as the built-in matrices do: hold an `rmk::state::NotReadyForSystemOff`, and in `wait_for_key` await the pin wait through its `ready_while`:

```rust
let pins = self.row_pins.each_mut().map(|pin| pin.wait_for_high());
let _ = self.not_ready.ready_while(select_array(pins)).await;
```

### Split central sleep using BLE Connection Subrating (tested on nrf52840 only)

Enable the `subrating` feature in your `Cargo.toml` to let a sleeping central skip connection events while still switching back to the fast intervals in one step.

The key press that wakes the keyboard costs up to ~232ms (~116ms on average) when it lands on the peripheral half; keys on the central half are never delayed. The link is back on the active parameters right after that, which is cheap enough to shorten the timeout aggressively:

```toml
[rmk]
split_central_sleep_timeout_seconds = 60
```

With no host connected the central skips further: the waking peripheral key press costs ~472ms on average and up to ~945ms, and the central draws ~22µA, nearly the same as the peripheral (~21µA).

## External VCC

Some boards, such as the nice!nano have an external 3.3V regulator that can be used to power the LEDs. If not used, the regulator can be disabled by pulling `P0_13` low to safe power.

In the case of the nice!nano, this can be done by adding the following line to `main.rs`

```rust
    // Disable external voltage regulator
    Output::new(peripherals.P0_13, Level::Low, OutputDrive::Standard).persist();
```

or the following snippet to your `keyboard.toml`:

```toml
[[output]]
pin = "P0_13"
initial_state_active = false
```
