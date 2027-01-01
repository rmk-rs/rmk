# Behavior

The `[behavior]` section contains configuration for how different keyboard actions should behave:

```toml
[behavior]
tri_layer = { upper = 1, lower = 2, adjust = 3 }
```

::: note Rust API only
`default_layer` (the base layer at startup) and `tap` (`TapConfig`) can be set when you build `BehaviorConfig` in Rust.
:::

## Mouse keys

Use `[behavior.mouse_key]` to tune keyboard-driven cursor movement and scrolling. Each field is optional.

```toml
[behavior.mouse_key]
initial_speed = 150
max_speed = 1200
acceleration_time = "200ms"
scroll_speed = 10
```

| Field | Default | Effect |
| --- | --- | --- |
| `initial_speed` | `0` | Starting cursor speed in HID counts per second, from 0 through `max_speed`. Raise it for more travel on short presses. |
| `max_speed` | `600` | Cursor speed reached by holding a direction key, in counts per second (1–65535). |
| `acceleration_time` | `"200ms"` | Time to reach `max_speed` from `initial_speed` on a linear ramp. Use `"0ms"` for constant speed. Accepts whole milliseconds or seconds, up to 65535ms. |
| `scroll_speed` | `10` | Normal vertical and horizontal scroll rate in wheel units per second (1–65535). |

Pressing a direction key immediately sends one count, even with zero initial speed. Each update applies the current speed to the elapsed time, including the last interval when you release the key. During acceleration, update timing can therefore affect how far a short tap moves. The host's pointer settings determine how far the cursor travels on screen.

A wheel key starts with one scroll unit and repeats while held. An encoder bound to a wheel key scrolls once per detent.

Hold a speed key with a direction or wheel key to select a fixed rate:

| Key (also available in Vial) | Cursor | Wheel |
| --- | --- | --- |
| `MouseAccel0` (slow) | ¼ of `max_speed` | ¼ of `scroll_speed` |
| `MouseAccel1` (medium) | ½ of `max_speed` | `scroll_speed` |
| `MouseAccel2` (sprint) | 2 × `max_speed` | 2 × `scroll_speed` |

For example, with `max_speed = 1200`, hold `MouseAccel2` while moving at full speed to sprint at 2400 counts/s. Releasing sprint resumes the normal ramp at the elapsed hold time. Leaving slow or medium restarts the ramp. If you hold several speed keys, the lowest numbered key wins.

With the Rust API, set `BehaviorConfig.mouse_key` to `MouseKeyConfig::new(150, 1200, 200, 10)` for the example above. The third argument is in milliseconds.

## Tri Layer

Tri-layer enables a third layer (often called `adjust`) automatically when two other layers (`upper` and `lower`) are both active.

You can enable Tri-Layer by specifying the `upper`, `lower` and `adjust` layers in the `tri_layer` sub-table:

```toml
[behavior.tri_layer]
upper = 1
lower = 2
adjust = 3
```

In this example, when both layers 1 (`upper`) and 2 (`lower`) are active, layer 3 (`adjust`) will also be enabled.

## Sticky key

Sticky keys (`SK(action)`, `OSM(modifier)`, and `OSL(layer)`) activate their inner action immediately on press and keep it active after release until a release condition or timeout ends it. Tapping the same sticky key again before using it cancels it, and tapping a different `OSL` replaces an unused one; holding it past `hold_timeout`—or pressing a non-ignored key while holding it—turns it into a normal held key that releases when you let go.

Use `[behavior.sticky_key]` to configure the default sticky profile, and `[behavior.sticky_key.profiles.<name>]` to define named profiles that inherit unset fields from the default:

```toml
[behavior.sticky_key]
release_on = ["after_next_release"]
wait_timeout = "1s"
hold_timeout = "250ms"

[behavior.sticky_key.profiles.quick]
release_on = ["after_next_press"]

[behavior.sticky_key.profiles.alt_tab]
release_on = ["before_next_press"]
ignore = ["Tab", "WM(Tab, LShift)", "Modifier"]
wait_timeout = "0ms"
```

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `release_on` | array of strings | `["after_next_release"]` | Events that release a sticky key after source release. Allowed values: `before_next_press`, `after_next_press`, `after_next_release`, `layer_enter` (any layer turns on, including the auto mouse layer), `layer_exit` (the layer the sticky key is bound on turns off; the default layer never does). An empty list (`[]`) leaves the sticky key active until timeout or cancellation, even if you tap another `OSL`. |
| `ignore` | array of strings | `[]` | Key group whose presses do not consume a waiting sticky key (`wait_timeout` pauses while the key is held and restarts on release) and do not trigger hold detection while the sticky key is held. Accepts built-in groups (e.g. `"Modifier"`, `"Mouse"`, `"LeftHand"`), actions (e.g. `"Tab"`, `"WM(Tab, LShift)"`), or matrix positions (e.g. `"(0, 6)"`), using the same syntax as `[[behavior.auto_mouse_layer]].deactivate_except`. |
| `wait_timeout` | string | `"1s"` | Maximum time a released sticky key waits for a consumer (`ms` or `s`, up to `65535ms`). Use `"0ms"` to disable timeout. |
| `hold_timeout` | string | `"250ms"` | Hold duration after which releasing the sticky key ends it immediately instead of waiting (`ms` or `s`, up to `65535ms`). Use `"0ms"` to disable duration checks. Has no effect with `repeat`. |
| `repeat` | boolean | `false` | For `SK(WM(key, modifiers))`: hold only the modifiers and tap the key on every press, instead of cancelling on the second press. Needs a `release_on` condition or a `wait_timeout` to end it. |

The three next-key release modes are mutually exclusive:

- `after_next_release` (default): keeps the sticky action active until the next non-ignored key is released or another key is pressed, so only one key gets it during fast typing.
- `after_next_press`: releases the sticky action right after the next non-ignored key is pressed (quick-release mode).
- `before_next_press`: releases the sticky action before the next non-ignored key is sent (useful for switcher profiles such as `alt_tab`).

Use `repeat` for a one-key window switcher. With this profile, each press of `SK(WM(Tab, LAlt), swap)` sends `Alt+Tab` and `Alt` stays held in between. Pressing another key, or leaving the layer the switcher is on, releases `Alt`; to let other keys use `Alt` too, remove `before_next_press`. Hold `Shift` to go backwards.

```toml
[behavior.sticky_key.profiles.swap]
repeat = true
release_on = ["before_next_press", "layer_exit"]
wait_timeout = "0ms"
```

To end the switcher when you release a momentary layer, bind it on that layer. A `_` there uses the binding from a lower layer, so releasing the momentary layer doesn't end it. A one-shot layer (`OSL`) turns off after one key, so a switcher bound on it ends after one tap.

Modifier keys, `LM` and other sticky modifiers don't use up a waiting sticky modifier: after tapping `OSM(LShift)`, holding `LCtrl` and pressing `A` sends `Ctrl+Shift+A`.

Sticky keys can't be used in tap-dance or tap-hold slots. Vial's tap-dance editor still offers `OSM` and `OSL`, but RMK rejects the write and keeps the previous tap dance.

Attach a named profile in your keymap as an optional second argument: `OSM(LAlt, alt_tab)`, `OSM(LShift, quick)`, `OSL(1, quick)`, or `SK(A, quick)`.

### Editing profiles with Rynk

When you build with [Rynk](../features/rynk), you can edit the default profile and named profiles at runtime without reflashing, including their `ignore` lists. With the `storage` feature enabled, RMK saves your changes to flash.

To reserve extra named profile slots for runtime editing, set [`[rmk].max_sticky_profiles`](./rmk_config#behavior-configuration) (free slots start with the built-in defaults and empty `ignore`). Custom `ignore` items share the [`[rmk].key_group_pool_size`](./rmk_config#behavior-configuration) pool with `auto_mouse_layer`; by default RMK reserves 32 extra entries (96 bytes) for runtime edits on top of the compiled-in lists.

::: warning Flash with `clear_layout = true` after changing profile names
RMK saves runtime edits by numeric index, numbering named profiles in alphabetical order. After you add, remove, or rename a profile in `keyboard.toml`, [flash once with `clear_layout = true`](../features/storage#when-stored-data-is-erased) so saved edits don't apply to the wrong profile.
:::

## Combo

In the `combo` sub-table, you can configure the keyboard's combo key functionality. Combo allows you to define a group of keys that, when pressed simultaneously, will trigger a specific output action.

Combo configuration includes the following parameters:

- `timeout`: Defines the maximum time window for pressing all combo keys. If the time exceeds this, the combo key will not be triggered. The format is a string, which can be milliseconds (e.g. "200ms") or seconds (e.g. "1s"). Defaults to 50ms.
- `prior_idle_time`: An optional cooldown window after any key press before a combo can start recording. This helps prevent accidental combo triggers during fast typing. The format is a string (e.g. `"130ms"`). If not set, there is no idle check (equivalent to ZMK's `require-prior-idle-ms`).
- `combos`: An array containing all defined combos. Each combo configuration is an object containing the following attributes:
  - `actions`: An array of strings defining the keys that need to be pressed simultaneously to trigger the combo action.
  - `output`: A string defining the output action to be triggered when all keys in `actions` are pressed simultaneously.
  - `layer`: An optional parameter, a number, specifying which layer the combo is valid on. If not specified, the combo is valid on all layers.

Here is an example of combo configuration:

```toml
[behavior.combo]
timeout = "150ms"
prior_idle_time = "130ms"  # optional, prevents accidental triggers during fast typing
combos = [
  # Press J and K keys simultaneously to output Escape key
  { actions = ["J", "K"], output = "Escape" },
  # Press F and D keys simultaneously to output Tab key, but only valid on layer 0
  { actions = ["F", "D"], output = "Tab", layer = 0 },
  # Three-key combo, press A, S, and D keys to switch to layer 2
  { actions = ["A", "S", "D"], output = "TO(2)" }
]
```

## Macro

The `macro` sub-table defines the default macros. [Keyboard macros](./keymap_configuration/keyboard_macros.md) explains what each operation does and the limits a macro must follow.

Each operation has an `operation` name and, depending on it, a `keycode`, `duration` or `text` field:

```toml
[[behavior.macro.macros]]
operations = [
  { operation = "down", keycode = "_" }, # [!code focus:6]
  { operation = "up", keycode = "_" },
  { operation = "tap", keycode = "_" },
  { operation = "delay", duration = "0ms" },
  { operation = "text", text = "foo" },
  { operation = "pause_for_release" },
]
```

- `keycode` takes a [keycode](./keymap_configuration/keycodes.md) or a single action such as `WM(A, LCtrl)`, `MO(1)` or `Macro(n)`. Tap-hold, tap-dance, and sticky keys (`MT`, `LT`, `TH`, `TT`, `TD`, `SK`, `OSM`, `OSL`) are not accepted.
- `duration` takes a time such as `100ms` or `1s`, at most 65535 ms.
- `text` is ASCII.

```toml
# Outputs "Hello"
[[behavior.macro.macros]]
operations = [
    { operation = "text", text = "Hello" }
]

# Outputs "Hello" with a 1 second delay after the first letter
[[behavior.macro.macros]]
operations = [
    { operation = "down", keycode = "LShift" },
    { operation = "tap", keycode = "H" },
    { operation = "up", keycode = "LShift" },
    { operation = "delay", duration = "1s" },
    { operation = "tap", keycode = "E" },
    { operation = "tap", keycode = "L" },
    { operation = "tap", keycode = "L" },
    { operation = "tap", keycode = "O" },
]
```

## Morse (and TapDance)

Use the `[behavior.morse]` sub-table to configure tap-hold, home-row mods, tap-dance, and full morse keys. Morse is a superset of [tap dance](https://docs.qmk.fm/features/tap_dance) that maps combinations of taps and holds to actions.

Define morse keys as a list under `[behavior.morse]`:

```toml
[behavior.morse]
morses = [
  # ... morse entries ...
]
```

RMK supports three ways to define a morse key.

### Define a morse key

#### 1. Vial-style Tap Dance

Compatible with Vial's Tap Dance. Define up to four actions:

1. `tap`: Action triggered on a single tap.
2. `hold`: Action triggered when you hold the key past `hold_timeout`.
3. `hold_after_tap`: Action triggered when you tap the key once and then hold it.
4. `double_tap`: Action triggered when you tap the key twice within `gap_timeout`.

Example:

```toml
[behavior.morse]
morses = [
  # A Vial-style tap dance key
  { tap = "F1", hold = "MO(1)", hold_after_tap = "MO(2)", double_tap = "F2" }
]
```

#### 2. Tap and Hold Arrays

An extended tap dance that maps sequential tap counts and holds after a given number of taps:

- `tap_actions`: Actions triggered by sequential taps within `gap_timeout`. For example, `tap_actions = ["F1", "F2", "F3"]` triggers `F1` on a single tap, `F2` on a double tap, and `F3` on a triple tap. Reaching the last entry fires immediately and ends the sequence.
- `hold_actions`: Actions triggered when you hold the key, indexed by the number of taps _before_ the hold. The first entry is a plain hold, the second is a hold after one tap, and so on. For example, `hold_actions = ["MO(1)", "MO(2)", "MO(3)"]` maps plain hold to `MO(1)`, hold after one tap to `MO(2)`, and hold after two taps to `MO(3)`.

Example:

```toml
[behavior.morse]
morses = [
  # A morse key defined with tap and hold action arrays
  { tap_actions = ["F1", "F2", "F3", "F4", "F5"], hold_actions = ["MO(1)", "MO(2)", "MO(3)", "MO(4)", "MO(5)"] }
]
```

#### 3. Full Morse Patterns

Assign actions to arbitrary [Morse code](https://en.wikipedia.org/wiki/Morse_code)-style sequences of taps and holds:

- `morse_actions`: A list of pattern-to-action mappings. Represent a tap with `.` or `0` and a hold with `_`, `-`, or `1` (for example, `"-.-."`, `"_._."`, or `"1010"` for `C`). Each pattern can have up to 15 steps.

Example:

```toml
[behavior.morse]
morses = [
  # A morse key defined using full Morse patterns
  { morse_actions = [
        { pattern = ".-", action = "A" },
        { pattern = "-...", action = "B" },
        { pattern = "-.-.", action = "C" },
        { pattern = "-..", action = "D" },
    ], profile = "MRZ" },
]
```

::: warning
The three definition styles are mutually exclusive. For each morse key, choose only one approach:

- Full Morse: `morse_actions`
- Tap and Hold Arrays: `tap_actions` and/or `hold_actions`
- Vial-style: `tap`, `hold`, `hold_after_tap`, `double_tap`

Mixing fields from different styles in one definition is not allowed.
:::

### Profile

A morse profile configures the decision mode and timeouts for a morse or tap-hold key. Enable at most one decision mode (`normal_mode`, `permissive_hold`, or `hold_on_other_press`). Named profiles inherit any omitted field from `[behavior.morse]`.

| Field                 | Default               | Effect                                                                                                                                                                           |
| --------------------- | --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `normal_mode`         | `true` (default mode) | Decides tap or hold on key release or when `hold_timeout` expires. Used when neither `permissive_hold` nor `hold_on_other_press` is set.                                         |
| `permissive_hold`     | `false`               | Triggers hold when another key is pressed and released while the morse key is held. Recommended with `enable_flow_tap = true`.                                                   |
| `hold_on_other_press` | `false`               | Triggers hold immediately when another key is pressed while the morse key is held.                                                                                               |
| `unilateral_tap`      | `false`               | _(Experimental)_ Resolves as a tap when another key on the same hand (set in [`layout.map`](./layout#assigning-a-hand-to-each-key)) is tapped while held.                        |
| `enable_flow_tap`     | `false`               | Triggers tap immediately when pressed within `prior_idle_time` of the previous key press (useful for home-row mods).                                                             |
| `prior_idle_time`     | `"120ms"`             | _(Global `[behavior.morse]` only)_ Idle window for `enable_flow_tap`.                                                                                                            |
| `hold_timeout`        | `"250ms"`             | Duration a key must be held to trigger a hold (max `8191ms`).                                                                                                                    |
| `gap_timeout`         | `"250ms"`             | Max pause between taps or holds in a multi-step morse or tap-dance sequence (max `8191ms`). Unused by simple tap-hold keys.                                                      |
| `quick_tap_timeout`   | Disabled              | Re-pressing the same key within this window after release holds the tap action for auto-repeat instead of triggering a hold (max `8191ms`). Set `"0ms"` to disable in a profile. |

#### Default profile for Morse/TapDance/TapHold

Configure the default profile directly under `[behavior.morse]`. Any morse or tap-hold key without an explicit profile uses this default.

Examples:

```toml
# This default setting enables HRM with all tap-hold features
[behavior.morse]
enable_flow_tap = true
prior_idle_time = "120ms"
hold_on_other_press = true
hold_timeout = "250ms"
gap_timeout = "250ms"
```

```toml
# This default setting enables fast modifiers without HRM
[behavior.morse]
enable_flow_tap = false
hold_on_other_press = true
hold_timeout = "200ms"
gap_timeout = "200ms"
```

```toml
# This default setting is the most basic configuration
[behavior.morse]
enable_flow_tap = false
hold_timeout = "250ms"
gap_timeout = "250ms"
```

#### Per-key profiles for Morse, TapDance, Tap Hold fine tuning

Define named per-key profiles under `[behavior.morse.profiles]`. Reference a profile by name from:

- Tap-hold keys in the keymap via their optional third argument:
  - `TH(key-tap, key-hold, <profile_name>)`
  - `MT(key, modifier, <profile_name>)`
  - `LT(n, key, <profile_name>)`
- Morse definitions in `[behavior.morse].morses` via the `profile` field.

Typical named profiles:

```toml
[behavior.morse.profiles]
# Recommended for home-row mods (with enable_flow_tap = true)
HRM = { unilateral_tap = true, permissive_hold = true, hold_timeout = "250ms", gap_timeout = "250ms" }

# Recommended for fast layer or modifier holds without HRM (for example, thumb keys)
FH = { enable_flow_tap = false, hold_on_other_press = true, unilateral_tap = false, hold_timeout = "200ms", gap_timeout = "200ms" }

# Recommended for multi-step morse keys
MRZ = { normal_mode = true, unilateral_tap = false, hold_timeout = "200ms", gap_timeout = "200ms" }
```

Reference a profile in your layer config:

```toml
[[keymap.layer]]
keys = """
MT(A, LShift, HRM)
LT(1, A, FH)
TH(A, B, MRZ)
"""
```

### Global Configuration Limits

Control morse resource limits in `[rmk]`:

- `max_morses`: Maximum number of morse keys (default `8`, range `0`–`255`).
- `max_morse_profiles`: Capacity of the named profile table in `[behavior.morse.profiles]` (default `16`, range `0`–`255`).
- `max_patterns_per_key`: Maximum number of patterns (such as `".-"`) or actions in a single morse key (default `8`, range `4`–`32`).

```toml
[rmk]
max_morses = 10  # Support up to 10 morse keys
max_patterns_per_key = 32  # Support up to 32 patterns per morse key
```

A Vial-style tap dance (`tap`, `hold`, `hold_after_tap`, `double_tap`) requires at least 4 patterns. RMK raises `max_morses` and `max_patterns_per_key` automatically to fit the keys defined in `keyboard.toml`, so only set them to reserve room for keys added later (for example through Vial or Rynk). A single key cannot exceed 32 patterns; the build fails above that limit.

::: warning Vial Compatibility
Although the firmware supports all three morse definition styles, Vial can only display and edit the four Vial-style actions: single tap (`.`), hold (`-`), double tap (`..`), and hold-after-tap (`.-`). Longer patterns defined with `morse_actions` or extended `tap_actions` are not visible or editable in Vial.
:::

### Comprehensive Example

Here is a complete morse configuration:

```toml
[rmk]
# Maximum number of morses keyboard can store (max 255)
max_morses = 9
# Maximum number of patterns a morse key can handle (max 32)
max_patterns_per_key = 32

[behavior.morse]
# default profile for morse, tap dance and tap-hold keys:
enable_flow_tap = true
prior_idle_time = "120ms"  # flow_tap needs this
hold_on_other_press = true
hold_timeout = "250ms"
gap_timeout = "250ms"

# list of morse (tap dance) keys:
morses = [
  # td(0): Function key that outputs F1 on tap, F2 on double tap, layer 1 on hold
  { tap = "F1", double_tap = "F2", hold = "MO(1)" },

  # td(1): Modifier key that outputs Shift on hold, Alt on hold after tap
  { tap = "LCtrl", hold = "LShift", hold_after_tap = "LAlt" },

  # td(2): Navigation key that outputs Tab on tap, Escape on double tap, layer 2 on hold
  { tap = "Tab", hold = "MO(2)", double_tap = "Escape" },

  # td(3): Extended morse for function keys
  { tap_actions = ["F1", "F2", "F3", "F4", "F5"], hold_actions = ["MO(1)", "MO(2)", "MO(3)", "MO(4)", "MO(5)"] },

  # td(4): the morse ABC
  { morse_actions = [
      { pattern = ".-", action = "A" },
      { pattern = "-...", action = "B" },
      { pattern = "-.-.", action = "C" },
      { pattern = "-..", action = "D" },
      { pattern = ".", action = "E" },
      { pattern = "..-.", action = "F" },
      { pattern = "--.", action = "G" },
      { pattern = "....", action = "H" },
      { pattern = "..", action = "I" },
      { pattern = ".---", action = "J" },
      { pattern = "-.-", action = "K" },
      { pattern = ".-..", action = "L" },
      { pattern = "--", action = "M" },
      { pattern = "-.", action = "N" },
      { pattern = "---", action = "O"},
      { pattern = ".--.", action = "P" },
      { pattern = "--.-", action = "Q" },
      { pattern = ".-.", action = "R" },
      { pattern = "...", action = "S" },
      { pattern = "-", action = "T" },
      { pattern = "..-", action = "U" },
      { pattern = "...-", action = "V" },
      { pattern = ".--", action = "W" },
      { pattern = "-..-", action = "X" },
      { pattern = "-.--", action = "Y" },
      { pattern = "--..", action = "Z" }
    ], profile = "MRZ" }
]

# these can be used to override the default morse profile given in [behavior.morse]
[behavior.morse.profiles]
# for home row mod
HRM = { unilateral_tap = true, permissive_hold = true, hold_timeout = "250ms", gap_timeout = "250ms" }
# for "real" morse
MRZ = { normal_mode = true, unilateral_tap = false, hold_timeout = "200ms", gap_timeout = "200ms" }
# for "fast" modifiers (for example on thumb keys)
PN = { hold_on_other_press = true, unilateral_tap = false, hold_timeout = "250ms", gap_timeout = "250ms" }
```

### Using Morse (Tap Dance) in Keymaps

Reference a morse key in your keymap by its 0-based index with either `Morse(n)` or `TD(n)`:

```toml
[layout]
rows = 4
cols = 3
map = """
(0,0) (0,1) (0,2)
(1,0) (1,1) (1,2)
(2,0) (2,1) (2,2)
(3,0) (3,1) (3,2)
"""

[keymap]
# Layers 0 and 1 are defined below; layer 2 (referenced by LT(2, ...) and TG(2)) stays empty
layers = 3

[[keymap.layer]]
keys = """
A      B              C
TD(0)  TD(1)          TD(2)
LCtrl  MO(1)          LShift
OSL(1) LT(2, Kc9, PN) LM(1, LShift | LGui)
"""

[[keymap.layer]]
keys = """
_ TT(1) TG(2)
_ _     _
_ _     _
_ _     _
"""
```

Here `TD(0)`, `TD(1)`, and `TD(2)` reference morse definitions by index, and the trailing `PN` in `LT(2, Kc9, PN)` selects the named profile defined above. `keys` and `map` blocks hold data only.

## Fork

In the `fork` sub-table, you can configure the keyboard's state-based key fork functionality. Forks allow you to define a trigger key and condition-dependent possible replacement keys. When the trigger key is pressed, the condition is checked by the following rule: If any of the `match_any` states are active AND none of the `match_none` states are active, the trigger key will be replaced with positive_output; otherwise, it will be replaced with the negative_output. By default, the modifiers listed in `match_any` will be suppressed (even the one-shot modifiers) for the time the replacement key action is executed. However, with `kept_modifiers` some of them can be kept instead of automatic suppression.

Fork configuration includes the following parameters:

- `forks`: An array containing all defined forks. Each fork configuration is an object containing the following attributes:
  - `trigger`: Defines the triggering key, or a list of keys. A list creates one fork per key, each counting toward `max_forks`.
  - `negative_output`: A string defining the output action to be triggered when the conditions are not met. If omitted, the trigger key is left alone and no modifiers are suppressed (optional)
  - `positive_output`: A string defining the output action to be triggered when the conditions are met. Defaults to the trigger key (optional)
  - `layers`: A list of layers the trigger key must come from. Defaults to all layers (optional)
  - `match_any`: A string defining a combination of modifier keys, lock LEDs, mouse buttons (optional)
  - `match_none`: A string defining a combination of modifier keys, lock LEDs, mouse buttons (optional)
  - `kept_modifiers`: A string defining a combination of modifier keys, which should not be 'suppressed' from the keyboard state for the time the replacement action is executed (optional)
  - `bindable`: Enables the evaluation of not yet triggered forks on the output of this fork to further manipulate the output. Advanced use cases can be solved using this option (optional)

Each fork must set at least one of `match_any` and `match_none`; the build fails otherwise.

For `match_any`, `match_none` the legal values are listed below (many values may be combined with "|"):

- `LShift`, `LCtrl`, `LAlt`, `LGui`, `RShift`, `RCtrl`, `RAlt`, `RGui` (these include the effect of explicitly held and one-shot modifiers too)
- `CapsLock`, `ScrollLock`, `NumLock`, `Compose`, `Kana`
- `MouseBtn1` .. `MouseBtn8`

Here is a sample of fork configuration with random examples:

```toml
[behavior.fork]
forks = [
  # Shift + '.' output ':' key
  { trigger = "Dot", negative_output = "Dot", positive_output = "WM(Semicolon, LShift)", match_any = "LShift|RShift" },

  # Shift + ',' output ';' key but only if no Alt is pressed
  { trigger = "Comma", negative_output = "Comma", positive_output = "Semicolon", match_any = "LShift|RShift", match_none = "LAlt|RAlt" },

  # left bracket outputs by default '{', with shifts pressed outputs '['
  { trigger = "LeftBracket", negative_output = "WM(LeftBracket, LShift)", positive_output = "LeftBracket", match_any = "LShift|RShift" },

  # Flip the effect of shift on 'x'/'X'
  { trigger = "X", negative_output = "WM(X, LShift)", positive_output = "X", match_any = "LShift|RShift" },

  # F24 usually outputs 'a', except when Left Shift or Ctrl pressed, in that case triggers a macro
  { trigger = "F24", negative_output = "A", positive_output = "Macro1", match_any = "LShift|LCtrl" },

  # Swap Z and Y keys if MouseBtn1 is pressed (on the keyboard) (Note that these must not be bindable to avoid infinite fork loops!)
  { trigger = "Y", negative_output = "Y", positive_output = "Z", match_any = "MouseBtn1", bindable = false },
  { trigger = "Z", negative_output = "Z", positive_output = "Y", match_any = "MouseBtn1", bindable = false },

  # Shift + Backspace output Delete key (inside a layer tap/hold)
  { trigger = "LT(2, Backspace)", negative_output = "LT(2, Backspace)", positive_output = "LT(2, Delete)", match_any = "LShift|RShift" },

  # Shift + Backspace output Delete key, but only on layer 0
  { trigger = "Backspace", negative_output = "Backspace", positive_output = "Delete", match_any = "LShift|RShift", layers = [0] },

  # Digits on layer 1 are typed without Shift, unless Ctrl is also held
  { trigger = ["Kc1", "Kc2", "Kc3"], layers = [1], match_any = "LShift", match_none = "LCtrl" },

  # Ctrl + play/pause will send next track. MediaPlayPause -> MediaNextTrack
  # Ctrl + Shift + play/pause will send previous track. MediaPlayPause -> MediaPrevTrack
  # Alt + play/pause will send volume up. MediaPlayPause -> AudioVolUp
  # Alt + Shift + play/pause will send volume down. MediaPlayPause -> AudioVolDown
  # Ctrl + Alt + play/pause will send brightness up. MediaPlayPause -> BrightnessUp
  # Ctrl + Alt + Shift + play/pause will send brightness down. MediaPlayPause -> BrightnessDown
  # ( Note that the trigger and immediate trigger keys of the fork chain could be 'virtual keys',
  #   which will never output, like F23, but here multiple overrides demonstrated.)
    { trigger = "MediaPlayPause", negative_output = "MediaPlayPause", positive_output = "MediaNextTrack", match_any = "LCtrl|RCtrl", bindable = true },
  { trigger = "MediaNextTrack", negative_output = "MediaNextTrack", positive_output = "BrightnessUp", match_any = "LAlt|RAlt", bindable = true },
  { trigger = "BrightnessUp", negative_output = "BrightnessUp", positive_output = "BrightnessDown", match_any = "LShift|RShift", bindable = false },
  { trigger = "MediaNextTrack", negative_output = "MediaNextTrack", positive_output = "MediaPrevTrack", match_any = "LShift|RShift", match_none = "LAlt|RAlt", bindable = false},
  { trigger = "MediaPlayPause", negative_output = "MediaPlayPause", positive_output = "AudioVolUp", match_any = "LAlt|RAlt", match_none = "LCtrl|RCtrl", bindable = true },
  { trigger = "AudioVolUp", negative_output = "AudioVolUp", positive_output = "AudioVolDown", match_any = "LShift|RShift", match_none = "LCtrl|RCtrl", bindable = false }
]
```

Please note that the processing of forks happens after combos and before others, so the trigger key must be the one listed in your keymap (or combo output). For example if `LT(2, Backspace)` is in your keymap, then `trigger = "Backspace"` will NOT work, you should "replace" the full key and use `trigger = "LT(2, Backspace)"` instead, like in the example above. You may want to include `F24` or similar dummy keys in your keymap, and use them as trigger for your pre-configured forks, such as Shift/CapsLock dependent macros to enter unicode characters of your language.

Vial does not support fork configuration yet.

## Auto Mouse Layer

`[[behavior.auto_mouse_layer]]` is an array of entries. Each entry automatically activates a layer when X/Y cursor motion from a pointing device (e.g., PMW3610, trackball) is detected, and deactivates it after a `timeout` of inactivity. Scroll-only events do not trigger the layer.

When multiple pointing devices are present, set `device_id` on each entry to target the device. An entry without `device_id` acts as a fallback for any device not covered by a more specific entry — leave `device_id` unset on a single entry to use one shared configuration for every device.

Choose one of the following configurations. Each has at most one fallback entry.

Use a shared fallback with a device-specific override:

```toml
# Default for every pointing device.
[[behavior.auto_mouse_layer]]
target_layer = 3
timeout = "600ms"
threshold = 2

# Override for the second pointing device (device_id = 1).
[[behavior.auto_mouse_layer]]
device_id = 1
target_layer = 4
timeout = "500ms"
threshold = 5
```

To deactivate on non-mouse key presses while allowing modifier keys for Ctrl-click and similar actions:

```toml
[[behavior.auto_mouse_layer]]
target_layer = 5
deactivate_on_key = true
deactivate_except = ["Mouse", "LCtrl", "LShift", "LAlt", "LGui"]
```

To also extend the timeout on non-deactivating key presses, allowing repeated clicks without cursor movement:

```toml
[[behavior.auto_mouse_layer]]
target_layer = 6
deactivate_on_key = true
deactivate_except = ["Mouse", "LCtrl", "LShift", "LAlt", "LGui"]
reset_timeout_on_key = true
```

| Field                  | Type             | Default     | Description                                                                                                                                                                                                                                                           |
| ---------------------- | ---------------- | ----------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `device_id`            | integer          | —           | Pointing device id this entry applies to. Omit for a fallback that matches any device not covered by another entry. At most one fallback (and at most one entry per `device_id`) is allowed.                                                                          |
| `target_layer`         | integer          | —           | Layer index to activate (must be `< [keymap].layers`).                                                                                                                                                                                                                |
| `timeout`              | string           | `"500ms"`   | Inactivity duration before deactivation (e.g., `"600ms"`, `"2s"`).                                                                                                                                                                                                    |
| `threshold`            | integer          | `1`         | Minimum absolute X/Y delta to trigger motion (`>= 1`). Increase to filter sensor noise.                                                                                                                                                                               |
| `deactivate_on_key`    | bool             | `false`     | When `true`, pressing a key outside `deactivate_except` immediately deactivates `target_layer` (ignoring `timeout`). Keys are classified by their **resolved** action; see the limitation note below.                                                                 |
| `deactivate_except`    | array of strings | `["Mouse"]` | Key group spared from `deactivate_on_key`: built-in groups (e.g. `"Mouse"`, `"Modifier"`, `"LeftHand"`), actions (e.g. `"LCtrl"`, `"Space"`), or matrix positions (e.g. `"(3, 2)"`). A matching built-in group, action, or position is sufficient.                      |
| `reset_timeout_on_key` | bool             | `false`     | When `true`, key presses that do NOT deactivate `target_layer` push the `timeout` deadline forward (reset it to _now + `timeout`_). When `deactivate_on_key` is `false`, every key press extends the timeout.                                                         |

`deactivate_except` actions are matched against the resolved action too: `GraveEscape` matches as `Escape` or `Grave`, `Repeat` as the key it repeats, and a modifier key or modifier-only `WM` as its modifiers.

::: warning
Prefer a dedicated layer that is not bound to any manual keys (like `MO` or `TG`). The auto-mouse processor holds `target_layer` like a momentary `MO` key, so releasing it never turns off a manual `TG`/`TO` or another held `MO`/`LT` key. Pressing `TG(target_layer)` while auto-mouse is active toggles the layer off instead of pinning it on.

Entries that share the same `target_layer` cooperate: the layer stays active until the last device stops moving, so per-device `timeout`/`threshold` differences on a shared layer are safe.
:::

::: warning Limitation: keys that cannot be classified

Keys that emit no keycode or standalone modifier — layer keys (`MO`, `TG`, `TO`, `DF`, `TT`, `LM`, `OSL`), macro trigger keys (`MACRO(...)`), user keys, and keyboard control keys (bootloader, reboot, ...) — cannot be classified; they never trigger immediate deactivation (only `timeout` clears the layer) and extend the deadline when `reset_timeout_on_key` is set.

By contrast, sticky keys (`SK`, `OSM`), `Again` / `Repeat`, `GraveEscape`, and macro press/release/tap actions are classified by their resolved action (and `SK`/`OSM` preserve their physical key position and hand for `deactivate_except`); text macro characters bypass action resolution.

:::

::: note Event Configuration

- **Subscriber Slots**: RMK reserves the `pointing` and `action` subscribers that this layer needs, so you don't need to change `subs`. See [Event Configuration](./event.md).
- **Buffer Size**: If pointing events are dropped under high-frequency input, increase `[event.pointing].channel_size` (default `8`).
  :::

::: note Rust API
Configure the layer via `BehaviorConfig` and run the helper future alongside your other keyboard tasks. Subscriber slots are resolved from `keyboard.toml`'s `[event]` section at build time, so point `KEYBOARD_TOML_PATH` (set in `.cargo/config.toml`) to a `keyboard.toml` and increment `[event.pointing].subs` by `1` there as well. `[event.action].subs` is reserved automatically when `[rmk].max_auto_mouse_layers` is non-zero.

The number of entries defaults to `2` without a `keyboard.toml`; with one it is auto-derived from `[[behavior.auto_mouse_layer]]` (`0` when absent), so set `[rmk].max_auto_mouse_layers` explicitly to override.

The TOML `deactivate_except` list becomes `AutoMouseLayerConfig::deactivate_except`, a `&'static KeyGroup` (defaulting to `KeyGroup::mouse()`), in the Rust API. Custom actions and positions are limited by [`[rmk].max_key_group_items`](./rmk_config#behavior-configuration) (built-in groups don't count toward this limit). With Vial or Rynk enabled, custom items use the [`[rmk].key_group_pool_size`](./rmk_config#behavior-configuration) pool (shared with sticky profiles when Rynk is enabled), which RMK sizes automatically by default.

```rust
use embassy_time::Duration;
use rmk::config::{AutoMouseLayerConfig, BehaviorConfig};
use rmk::heapless::Vec;
use rmk::types::action::Action;
use rmk::types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
use rmk::types::keycode::{HidKeyCode, KeyCode};

static MOUSE_AND_MODS: KeyGroup = KeyGroup::from_array(
    BuiltinKeyGroup::MOUSE,
    [
        KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
        KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LShift))),
    ],
);

// Configure the auto mouse layer. Each entry targets either a specific
// `device_id` or, when `device_id` is `None`, acts as a fallback for any
// device not covered by another entry.
let auto_mouse_layer = Vec::from_iter([
    AutoMouseLayerConfig::new(
        None,                       // fallback for every device
        3,                          // target_layer index
        Duration::from_millis(600), // timeout duration
        2,                          // threshold
    ),
    AutoMouseLayerConfig::new(
        Some(1),                    // device_id == 1
        4,
        Duration::from_millis(500),
        5,
    ),
    // Immediate deactivation on keys outside `deactivate_except`, sparing mouse keys and modifiers:
    AutoMouseLayerConfig::new(None, 5, Duration::from_millis(600), 1)
        .with_deactivate_on_key(&MOUSE_AND_MODS),
    // Extend the timeout on any non-deactivating key press so the layer stays
    // alive while the user is still interacting even without cursor motion.
    AutoMouseLayerConfig::new(None, 6, Duration::from_millis(600), 1)
        .with_deactivate_on_key(KeyGroup::mouse())
        .with_reset_timeout_on_key(),
]);
let behavior_config = BehaviorConfig {
    auto_mouse_layer,
    ..Default::default()
};

// include it in `run_all!` alongside the rest:
let mut auto_mouse_layer = rmk::processor::builtin::auto_mouse_layer::AutoMouseLayerProcessor::new(&keymap);
run_all!(
    matrix,
    keyboard,
    // ...other runnables
    auto_mouse_layer,
).await;
```

:::
