# RMK Internal Configuration

The `[rmk]` section defines configuration parameters used inside RMK. These parameters affect the firmware's behavior, memory usage, and performance. If you don't need to change these parameters, you can ignore this section.

## Configuration Example

```toml
[rmk]
# Maximum number of combos keyboard can store
max_combos = 8
# Maximum number of keys pressed simultaneously in a combo
max_combo_keys = 4
# Maximum number of forks for conditional key actions
max_forks = 8
# Maximum number of morse keys keyboard can store (max 255)
max_morses = 8
# Maximum number of named morse profiles, shared by morse and tap-hold keys (max 255)
max_morse_profiles = 16
# Maximum number of named sticky key profiles (auto-derived from [behavior.sticky_key.profiles] if unset, max 255)
max_sticky_profiles = 4
# Maximum number of simultaneously active sticky keys (default: 8, range: 1..=255)
max_active_stickies = 8
# Maximum custom actions and positions in a single key group (default: 16, max: 32)
max_key_group_items = 16
# Shared pool capacity (in 3-byte entries) for key-group items (auto-derived if unset)
# key_group_pool_size = 64
# Maximum number of patterns a morse key can handle (default: 8, min: 4, max: 32)
max_patterns_per_key = 8
# Maximum number of macros
max_macros = 32
# Bytes of macro memory shared by all macros
macro_space_size = 256
# Default debounce time in ms
debounce_time = 20
matrix_scan_interval_us = 100
# Report channel size
report_channel_size = 16
# Vial channel size
vial_channel_size = 4
# Flash channel size
flash_channel_size = 4
# The number of the split peripherals
num_split_peripherals = 0
# The number of available BLE profiles
num_ble_profiles = 3
# BLE Split Central sleep timeout in seconds (0 = disabled)
split_central_sleep_timeout_seconds = 0
# Maximum number of auto mouse layer entries (auto-derived from [[behavior.auto_mouse_layer]] if unset)
max_auto_mouse_layers = 2
# Rynk RX/TX buffer size in bytes. 488 bytes = 2*BLE maximum packet size
# rynk_buffer_size = 488
# Length of one dongle pairing window in seconds (dongle builds only)
# dongle_pairing_window_secs = 30
```

## Parameter Details

### Behavior Configuration

::: info

Increasing the number of combos, forks, morses (tap dances), and macros will increase memory usage.

:::

- `max_combos`: Maximum number of combos that the keyboard can store, default value is 8. This value must be between 0 and 255.
- `max_combo_keys`: Maximum number of keys that can be pressed simultaneously in a combo, default value is 4. This value must be between 0 and 16.
- `max_forks`: Maximum number of forks for conditional key actions, default value is 8. This value must be between 0 and 255.
- `max_morses`: Maximum number of morses that can be stored, default value is 8. This value must be between 0 and 255.
- `max_morse_profiles`: Capacity of the morse profile table (the named profiles in `[behavior.morse.profiles]`, referenced by morse and tap-hold keys), default value is 16. This value must be between 0 and 255.
- `max_sticky_profiles`: Capacity of the named sticky key profile table (`[behavior.sticky_key.profiles]`). Auto-derived from `keyboard.toml` if unset (`0` when no profiles are defined); defaults to 4 when building without `keyboard.toml`. Set this explicitly to reserve extra named slots for runtime editing over [Rynk](../features/rynk). Must be between 0 and 255.
- `max_active_stickies`: Maximum number of sticky keys that can be held, waiting, or consuming simultaneously, default value is 8. This value must be between 1 and 255.
- `max_key_group_items`: Maximum number of custom actions and matrix positions in one key group (`[[behavior.auto_mouse_layer]].deactivate_except` or `[behavior.sticky_key].ignore`). Built-in groups such as `"Mouse"` and `"Modifier"` don't count toward this limit. Defaults to 16; maximum is 32.
- `key_group_pool_size`: Capacity, in 3-byte entries, of the shared RAM pool that holds custom key-group items when Vial or Rynk is enabled. Each custom item takes one entry; built-in-only groups take none. RMK copies the compiled-in groups into the pool at boot: each `auto_mouse_layer` entry's `deactivate_except` and, with Rynk, the default sticky profile and defined named profiles' `ignore` lists (free profile slots start empty). Auto-derived by default to `max_auto_mouse_layers × max_key_group_items` plus, with Rynk, the compiled-in sticky `ignore` items and 32 entries of runtime headroom (`max(32, max_key_group_items)`). Set it explicitly to tune RAM usage (including `0` when there are no compiled-in custom items); the build fails if it can't hold the compiled-in groups.
- `max_patterns_per_key` : Maximum number of tap/hold patterns a morse key can handle, default value is 8. This value must be between 4 and 32. (Automatically raised to fit the largest `tap_actions` + `hold_actions` + `morse_actions` count among the configured morse keys.)
- `max_macros`: Maximum number of macros, default value is 32. This value must be between 0 and 255.
- `macro_space_size`: Bytes of memory all macros share, default value is 256. This value must be a multiple of 32 between 32 and 8192, and costs as many bytes of RAM. Saved macros take flash too, so a large value may need more [storage sectors](./storage). See [Keyboard macros](./keymap_configuration/keyboard_macros#limits) for how much a macro takes.

### Matrix Configuration

- `debounce_time`: Default key debounce time in milliseconds, default value is 20.
- `matrix_scan_interval_us`: Gap after complete normal-matrix active or polling scans, in microseconds. Defaults to 100 (0.1 ms); `0` removes the timed gap but still yields. Async GPIO idle wake and other matrix types are unchanged. This is not a fixed scan period or transport polling rate; nonzero waits are limited by the time driver's resolution.

### Channel Configuration

In RMK there are several channels used for communication between tasks. The length of the channel can be adjusted. Larger channel size means more events can be buffered, but it will increase memory usage.

Per-event pub/sub channels (key events, battery events, etc.) are configured separately in the [`[event]`](./event) section.

- `report_channel_size`: The length of report channel, default value is 16. Used for buffering HID reports to be sent to the host.
- `vial_channel_size`: The length of the legacy Vial channel, default value is 4. Used only by Vial builds with BLE enabled, where it buffers Vial packets received over BLE.
- `flash_channel_size`: The length of flash channel, default value is 4. Used for buffering flash storage operations.

### Rynk Protocol Configuration

These tune the [Rynk](../features/rynk) protocol and rarely need changing.

- `rynk_buffer_size`: Size of Rynk's send/receive frame buffers in bytes. Payload capacity and bulk batch sizes derive from it. Default value is 488, which fills exactly two BLE notifications. This value must be between 0 and 65535.

### Split Keyboard Configuration

- `num_split_peripherals`: The number of split peripherals, default value is 0. If peripherals are specified in `keyboard.toml`, this value is automatically set to the actual count. If you're using the Rust API without `[[split.peripheral]]` entries, set this manually to match your peripheral count. This value must be between 0 and 255; when the `split` feature is enabled, it is raised to at least 1.

### Wireless Configuration

- `num_ble_profiles`: The number of available Bluetooth profiles, default value is 3. This parameter defines how many Bluetooth paired devices the keyboard can store. This value must be between 0 and 255.
- `split_central_sleep_timeout_seconds`: Idle sleep timeout for unibody and split central keyboards in seconds, independent of transport. A non-zero value enables sleep after this many seconds without key or pointing activity while a host is listening. The default `0` disables that timeout; when no host is listening and none is being advertised to, the keyboard still sleeps 5 seconds after activity stops. Split peripherals follow the central's sleep state.
- `dongle_pairing_window_secs`: Length of one dongle pairing window in seconds, default value is 30. Used only by builds with the `dongle` feature. A dongle without a bonded keyboard repeats the window until one pairs. A bonded dongle opens it exactly once, at power-on, and afterwards reconnects only its bonded keyboard.

### Auto Mouse Layer Configuration

- `max_auto_mouse_layers`: Maximum number of `[[behavior.auto_mouse_layer]]` entries. Auto-derived from your config if unset; set explicitly to override (e.g. when using the Rust API without `keyboard.toml`).
