# Split keyboard

You can use the [`keyboard.toml`](./index#keyboardtoml) to define a split keyboard.

All split related configurations are defined under `[split]` section. The following is an example using BLE:

```toml
[split]
# split connection type
connection = "ble"

# Split central
[split.central]
# Central's matrix definition and offsets
rows = 2
cols = 2
row_offset = 0
col_offset = 0

# Central's ble addr. On nRF52 it's derived from the chip's device ID and this value is ignored;
# on RP2040/ESP32 it overrides the built-in default.
# ble_addr = [0x18, 0xe2, 0x21, 0x80, 0xc0, 0xc7]

# Central's matrix
[split.central.matrix]
matrix_type = "normal"
row_pins = ["P0_12", "P0_13"]
col_pins = ["P0_14", "P0_15"]

# Note there're TWO brackets, since the peripheral is a list
# Peripheral 0
[[split.peripheral]]
rows = 2
cols = 1
row_offset = 2
col_offset = 2
# Peripheral's ble addr. Same rules as the central's: ignored on nRF52, overrides the default on RP2040/ESP32.
# ble_addr = [0x7e, 0xfe, 0x73, 0x9e, 0x11, 0xe3]

# Peripheral 0's matrix definition
[split.peripheral.matrix]
matrix_type = "normal"
row_pins = ["P1_11", "P1_10"]
col_pins = ["P0_30"]

# Peripheral 1
[[split.peripheral]]
# Matrix definition
rows = 2
cols = 1
row_offset = 2
col_offset = 0
# Peripheral's ble addr. Same rules as the central's: ignored on nRF52, overrides the default on RP2040/ESP32.
# ble_addr = [0x7e, 0xfe, 0x71, 0x91, 0x11, 0xe3]

# Peripheral 1's matrix definition
[split.peripheral.matrix]
matrix_type = "normal"
row_pins = ["P1_11", "P1_10"]
col_pins = ["P0_30"]
```

Note that each board's region (`rows`/`cols` plus `row_offset`/`col_offset`) must not overlap another board's region in the whole keyboard's matrix — overlapping regions are rejected at build time.

The central tracks each peripheral's held matrix keys and releases them when
its link session ends. Each peripheral must fit in the 30-byte row-padded bitmap
(`rows * ceil(cols / 8) <= 30`). TOML configurations exceeding this limit are
rejected at build time; Rust callers must respect it when constructing
`PeripheralMatrixConfig`. Serial links do not detect physical disconnection;
their keys are released if the manager exits after a write error.

Each board can configure its [battery ADC](./wireless.md#split-battery-adc-configuration). For [left/right BLE battery reporting](./wireless.md#peripheral-battery-reporting-over-ble-gatt) on a measured pair, set `central_side = "left"` or `"right"` in `[split]`.

## Split keyboard matrix configuration

When using split, the input/output pins defined in the `[matrix]` section are not valid anymore. Instead, the input/output pins of split boards are defined in `[split.central.matrix]` and `[split.peripheral.matrix]`. The contents of the split matrix configuration are the same as for `[matrix]`. This means each peripheral and central keyboard also supports `direct_pin`.

The rows/cols in the `[layout]` section are the total number of rows/cols of the whole keyboard. For each split (central and peripherals), rows/cols/row_offset/col_offset should be defined to indicate the current split's position in the whole keyboard's layout. Suppose we have a 2-row + 5-col split, the left (central) is 2\*2, and the right (peripheral) is 2\*3, the positions should be defined as:

```toml
[split.central]
rows = 2 # The number of rows in central
cols = 2 # The number of cols in central
row_offset = 0 # The row offset, for central(left) it's 0
col_offset = 0 # The col offset, for central(left) it's 0

[[split.peripheral]]
rows = 2 # The number of rows in the peripheral
cols = 3 # The number of cols in the peripheral
row_offset = 0 # The row offset of the peripheral, peripheral starts from row 0, so the offset is 0
col_offset = 2 # The col offset of the peripheral. Central has 2 cols, so the col_offset should be 2 for the peripheral
```

## Split keyboard connection configuration

If you're using BLE, each board's address depends on the chip. On nRF52 it is derived from the chip's factory device ID (FICR) and `ble_addr` in `keyboard.toml` is ignored. On RP2040 and ESP32, RMK uses a built-in default address (the peripheral index is baked into each peripheral's default) which you can override with `ble_addr`.

If you're using serial, in `[split.central]` you need to define a list of serial ports; the number of items in the list should be the same as the number of peripherals. Serial split via `keyboard.toml` is generated for RP2040 only; on other chips the build fails with "Serial for chip ... isn't implemented yet", so use the [Rust API](#define-central-and-peripherals-via-rust) there.

```toml
[split]
connection = "serial"

[split.central]
..
# Two serial ports used in central. The order matters.
serial = [
    # Serial port which is connected to peripheral 0.
    { instance = "UART0", tx_pin = "PIN_0", rx_pin = "PIN_1" },
    # Serial port which is connected to peripheral 1.
    { instance = "UART1", tx_pin = "PIN_4", rx_pin = "PIN_5" },
]

# Peripheral 0
[[split.peripheral]]
..
# Serial port used in peripheral 0, it's a list with only one serial port element.
serial = [{ instance = "UART0", tx_pin = "PIN_0", rx_pin = "PIN_1" }]

# Peripheral 1
[[split.peripheral]]
..
serial = [{ instance = "UART0", tx_pin = "PIN_0", rx_pin = "PIN_1" }]
```

If you're using the Programmable IO (PIO) serial port with an RP2040 chip, substitute the UART serial port interface with the PIO block, e.g. `PIO0`. PIO needs the `rp2040` feature of the `rmk` crate. Setting `tx_pin` and `rx_pin` to the same pin selects half-duplex mode; different pins select full-duplex mode:

```toml
[split]
connection = "serial"

[split.central]
..
serial = [
    # Half-duplex serial port using Programmable IO block PIO0
    { instance = "PIO0", tx_pin = "PIN_0", rx_pin = "PIN_0" },
]

[[split.peripheral]]
..
serial = [{ instance = "PIO0", tx_pin = "PIN_0", rx_pin = "PIN_0" }]
```

## Enter a peripheral's bootloader

`Bootloader` keeps its existing behavior: it boots the central, even when the
binding is pressed on a peripheral. To target a peripheral instead, add the
non-default `split_peripheral_bootloader` Cargo feature to the `rmk` dependency
on **both the central and the peripheral**, and bind `PeripheralBootloader(id)`.
The ID is zero-based, matching the order of `[[split.peripheral]]` entries.

For example, use `PeripheralBootloader(0)` in a keymap layer or as a Morse
action to boot the first peripheral. In Rust, use
`kbctrl!(PeripheralBootloader(0))`. The request fires on release; it never falls
back to rebooting the central. The peripheral uses its own configured
[bootloader support](./bootloader.mdx).

The central also releases that peripheral's tracked matrix keys before sending
the request, so a held layer thumb does not leave a layer stuck. Other
peripherals' keys are unchanged.

This requires a working split link. Requests made while a BLE peripheral is
disconnected are not replayed when it reconnects; serial links do not detect
physical disconnection. Failed requests are not retried. Keep the board's
physical bootloader-entry method available for recovery.
Build both halves from the same RMK revision with matching split features.
Input forwarding continues after the request without a readiness handshake.
BLE disconnect cleanup releases any later tracked matrix presses. Serial links
have no disconnect boundary, so an in-flight press arriving after pre-command
cleanup can remain held across the peripheral's reset.
The new action has no standard VIA/Vial keycode; configure it in TOML or Rust.

## Split keyboard DFU configuration

DFU (see [Bootloader Configuration](./bootloader.mdx)) is configured globally via `[dfu]`. On a split keyboard, each side can additionally define its own `[split.central.dfu]` or `[split.peripheral.dfu]` section — for example to give the central an external flash DFU partition while the peripheral keeps an internal one, since each side may use different SPI pins or flash chips.

A side's `[dfu]` section **completely replaces** the global `[dfu]` for that side; options from the global section are not merged into it. When a side has no own `[dfu]` section, it falls back to the global `[dfu]`.

```toml
[split.central]
rows = 2
cols = 2

[split.central.matrix]
matrix_type = "normal"
row_pins = ["PIN_12", "PIN_13"]
col_pins = ["PIN_14", "PIN_15"]

# The central's DFU config: full replacement of the global [dfu] for this side.
[split.central.dfu]
led = "PIN_16"

# The central's DFU download slot lives on an external SPI flash.
[split.central.dfu.external_flash]
driver = "w25q"
flash_size = 8388608

[split.central.dfu.external_flash.spi]
instance = "SPI0"
sck = "PIN_18"
mosi = "PIN_19"
miso = "PIN_20"
cs = "PIN_17"

[[split.peripheral]]
rows = 2
cols = 1
row_offset = 2
col_offset = 2

# An empty [dfu] section means: internal DFU partition for this side —
# no external flash, no DFU LED. The global [dfu] is ignored for it.
[split.peripheral.dfu]
```

The empty `[split.peripheral.dfu]` above uses an internal DFU partition for the peripheral, with no external flash or DFU LED; use `[split.peripheral.dfu.external_flash]` to give the peripheral its own external flash instead. A peripheral without a `dfu` section simply uses the global `[dfu]`.

See `examples/use_config/rp2040_dfu_split_dfu_ext` for a complete example (central with external flash DFU, peripheral with internal DFU).

## Define central and peripherals via Rust

::: info
When using the Rust API without `[[split.peripheral]]` entries in `keyboard.toml`, you still need to set the peripheral count for build-time sizing:

```toml
[rmk]
num_split_peripherals = 2
```

`num_split_peripherals` only sets the number of peripherals used for split build-time sizing. It does not enable peripheral battery reporting. To use the Peripheral Battery Service from the Rust API, declare `battery_adc_pin` for the relevant peripheral in the same `keyboard.toml`, for example:

```toml
[rmk]
num_split_peripherals = 2

[[split.peripheral]]
battery_adc_pin = "P0_02"
```

Make sure `KEYBOARD_TOML_PATH` points to this file.
:::

In RMK, split keyboard's matrix are defined with row/col number and their offsets in the whole matrix.

### Central

Matrix configuration on the split central is quite similar with the general keyboard, the only difference is for split central, if you have offset for your central matrix, you need to specify the row and column offsets in the Matrix constructor:

```rust
// Suppose that the central matrix is col2row
let mut matrix = Matrix::<
    _,
    _,
    _,
    4,    // ROW
    7,    // COL
    true, // COL2ROW = true, set it to false to use ROW2COL matrix
    0,    // ROW_OFFSET
    0,    // COL_OFFSET
>::new(row_pins, col_pins, debouncer);
```

On the central, you should also run the peripheral manager for each peripheral. This task monitors the peripheral key changes and forwards them to central core keyboard task

import { Rust, Toml, Tab, Tabs } from '@theme'

<Tabs>
<Tab label={<Rust />}>

```rust title="BLE Split Central"
// BLE split central: the transport takes one `PeripheralMatrixConfig` per
// peripheral, loads the peripherals' stored addresses itself, and runs the
// peripheral managers and the scanner on its own BLE stack.
let mut ble_transport = BleTransport::new(
    controller,
    ble_addr,
    rmk_config,
    [PeripheralMatrixConfig {
        rows: 2,
        cols: 1,
        row_offset: 2,
        col_offset: 2,
    }],
);
run_all!(matrix, storage, ble_transport, keyboard).await;
```

</Tab>
<Tab label={<Rust />}>

```rust title="Serial Split Central"
// UART split central, arguments might be different for other microcontrollers, check the API docs or examples for other usages.
run_peripheral_manager(
    peripheral_id,
    uart_receiver,
    PeripheralMatrixConfig {
        rows: 2,
        cols: 1,
        row_offset: 2,
        col_offset: 2,
    },
),
```

</Tab>
</Tabs>

### Peripheral

Running split peripheral is simpler. For the peripheral, we don't need to specify the peripheral matrix's offsets (we've done that in the central!). So, the split peripheral API is like:

<Tabs>
<Tab label={<Rust />}>

```rust title="BLE Split Peripheral"
// Use normal matrix on the peripheral
let mut matrix = Matrix::<_, _, _, 4, 7, true>::new(row_pins, col_pins, debouncer);

// BLE split peripheral, arguments might be different for other microcontrollers, check the API docs or examples for other usages.
// The first argument is the peripheral's id, which should match the index of this peripheral in the `PeripheralMatrixConfig` array the central passes to `BleTransport::new`.
run_rmk_split_peripheral(peripheral_id, controller, ble_addr),
```

</Tab>
<Tab label={<Rust />}>

```rust title="Serial Split Peripheral"
// Use normal matrix on the peripheral
let mut matrix = Matrix::<_, _, _, 4, 7, true>::new(row_pins, col_pins, debouncer);
let uart_instance = BufferedUart::new(p.UART0, p.PIN_0, p.PIN_1, Irqs, tx_buf, rx_buf, uart::Config::default());

// UART split peripheral, arguments might be different for other microcontrollers, check the API docs or examples for other usages.
run_rmk_split_peripheral(uart_instance),
```

</Tab>
</Tabs>
