# Behavior

The `[behavior]` section contains configuration for how different keyboard actions should behave:

```toml
[behavior]
tri_layer = { upper = 1, lower = 2, adjust = 3 }
one_shot = { timeout = "1s" }
one_shot_modifiers = { activate_on_keypress = false }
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

## One-Shot

The `one_shot` sub-table contains common one-shot configuration (for both OSM and OSL)

Currently, there are only `timeout` field that specifies how long the one-shot modifier/layer remains active. When no key is pressed within this time, the one-shot modifier/layer will be canceled. `timeout` value is a string suffixed with `s` or `ms` (default: `1s`).

## One-Shot Modifiers

The `one_shot_modifiers` sub-table configures one-shot modifiers (OSM).

By default, one-shot modifiers do not activate on keypress and will be sent only when other key is pressed. You can change this behavior by setting `activate_on_keypress` to `true`. This behavior is also known as One-Shot Sticky Modifiers (OSSM).

If you press One-Shot Modifier again, it will be sent as a normal modifier key press and, therefore, released.

The `quick_release` option controls when the one-shot modifier is released:

- `false` (default): the modifier is included in the next key's press report and stays part of that report for as long as the key is held, including key repeat (chain mode, equivalent to ZMK `&skn`). No separate report is sent when the key is released.
- `true`: an extra report is sent right after the next key's press with the modifier removed (equivalent to ZMK `&skq`). Only the initial press of the next key is modified; key repeat will not include the modifier.

Default values:

```toml
[behavior.one_shot_modifiers]
activate_on_keypress = false
quick_release = false
```

OSSM example:

```toml
[behavior.one_shot_modifiers]
activate_on_keypress = true
```

Quick-release example:

```toml
[behavior.one_shot_modifiers]
quick_release = true
```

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

- `keycode` takes a [keycode](./keymap_configuration/keycodes.md) or a single action such as `WM(A, LCtrl)`, `MO(1)` or `Macro(n)`. Tap-hold and tap-dance keys (`MT`, `LT`, `TH`, `TT`, `TD`) are not accepted.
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

In the `morse` sub-table, you can configure the keyboard's morse functionality. Morse is a superset of the well-known [tap dance](https://docs.qmk.fm/features/tap_dance), enabling you to assign different actions to various combinations of taps and holds performed within a specific time window.

Morse keys are defined as a list under the `[behavior.morse]` section:

```toml
[behavior.morse]
morses = [
  # ... morse entries ...
]
```

RMK provides three methods for defining a Morse key.

### Define a morse key

#### 1. Vial-style Tap Dance

This method is fully compatible with Vial's Tap Dance, it defines four specific actions:

1. `tap`: The action to be triggered on the first tap. This is the default action when the key is tapped once.
2. `hold`: The action to be triggered when the key is held down (not tapped) beyond the tapping term.
3. `hold_after_tap`: The action to be triggered when the key is held down after being tapped once.
4. `double_tap`: The action to be triggered when the key is tapped twice within the tapping term.

Example:

```toml
[behavior.morse]
morses = [
  # A Vial-style tap dance key
  { tap = "F1", hold = "MO(1)", hold_after_tap = "MO(2)", double_tap = "F2" }
]
```

#### 2. Tap and Hold Arrays

This is an extended version of tap dance. It allows you to define sequences of actions for multiple taps and for holds that occur after a specific number of taps.

- `tap_actions`: An array of actions triggered by sequential taps. Each tap within the tapping term increments the tap count and triggers the corresponding action from the `tap_actions` array. For example, `tap_actions = ["F1", "F2", "F3"]` means a single tap triggers "F1", double tap triggers "F2", triple tap triggers "F3". Once the longest configured pattern is reached (the third tap here), the action fires immediately and the sequence ends; the next tap starts a new sequence.
- `hold_actions`: An array of actions triggered when the key is held, indexed by the number of taps _before_ the hold: the first entry is a plain hold, the second is a hold after one tap, and so on. For example, `hold_actions = ["MO(1)", "MO(2)", "MO(3)"]` means holding triggers "MO(1)", holding after one tap triggers "MO(2)", holding after two taps triggers "MO(3)".

Example:

```toml
[behavior.morse]
morses = [
  # A morse key defined with tap and hold action arrays
  { tap_actions = ["F1", "F2", "F3", "F4", "F5"], hold_actions = ["MO(1)", "MO(2)", "MO(3)", "MO(4)", "MO(5)"] }
]
```

#### 3. Full Morse Patterns

This is the most powerful method, allowing you to define actions based on [Morse code](https://en.wikipedia.org/wiki/Morse_code)-like patterns of taps and holds. This lets you assign a large number of actions to a single key

- `morse_actions`: A list of pattern-to-action mappings. The pattern is a tap/hold sequence, a tap is represented by a `.` or `0`, a hold is represented by a `_`, `-` or `1`. For example, the morse pattern of `C` can be described like this: `"-.-."` or `"_._."` or `"1010"`. The maximum length of the pattern is 15.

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
The three definition methods are mutually exclusive. For any single Morse key definition, you must choose only one of the following approaches:

- Full Morse: `morse_actions`
- Tap and Hold Arrays: `tap_actions` and/or `hold_actions`
- Vial-style: `tap`, `hold`, `hold_after_tap`, `double_tap`.

Mixing fields from different methods in the same definition is not allowed.
:::

### Profile

The `profile` of a morse key contains all tunable configurations of this morse key, such as behavior mode, timing configurations, etc.

::: tip

- `enable_flow_tap`: Enables HRM (Home Row Mod) mode. When enabled, the global `prior_idle_time` setting becomes functional. Defaults to `false`. Profiles may set this to override the global `[behavior.morse]` value; omitting it inherits the global value.
- `prior_idle_time`: _(global only)_ If the previous non-modifier key was pressed within this period before pressing the current tap-hold key, the tap action for the tap-hold behavior will be triggered. This parameter lives in `[behavior.morse]` (not in a per-key profile) and is effective only when `enable_flow_tap` is enabled for the key. Defaults to 120ms.
  :::

A profile contains the following fields:

- `unilateral_tap`: (Experimental) Enables unilateral tap mode. When enabled, tap action will be triggered when a key from "same" hand is pressed. In current experimental version, the "same" hand is calculated using the `<hand>`, which can be given in `layout.map`. This option is recommended to set to true when `enable_flow_tap` is set to true. In `normal_mode` the tap resolves when the same-hand key is pressed; in `permissive_hold` mode, when it is released. `hold_on_other_press` mode ignores this option, because the hold fires on the other key's press first.

- The morse mode, which can be set by enabling one of these:
  - `permissive_hold`: Enables permissive hold mode. When enabled, hold action will be triggered when a key is pressed and released during tap-hold decision. This option is recommended to set to true when `enable_flow_tap` is set to true.
  - `hold_on_other_press`: Enables hold-on-other-key-press mode. When enabled, hold action will be triggered immediately when any other key (including another tap-hold key) is pressed while a tap-hold key is being held. This provides faster modifier activation without waiting for the timeout. Defaults to `false`.
  - `normal_mode` : this is the default mode, when nor the `permissive_hold` nor the `hold_on_other_press` is set.

- `hold_timeout`: Defines the duration a tap-hold key must be pressed to determine hold behavior. If tap-hold key is released within this time, the key is recognized as a "tap". Holding it beyond this duration triggers the "hold" action when that hold pattern is final; if a longer configured morse pattern can still continue from the hold, RMK keeps the morse key unresolved until the sequence is completed. Defaults to 250ms. Maximum 8191ms (13-bit field).
- `gap_timeout`: Defines the duration a tap-hold key must be released to terminate a morse sequence. Buffered non-morse keys remain behind unresolved morse keys until the sequence resolves, preserving typing order during rollovers. Defaults to 250ms. Maximum 8191ms (13-bit field). Note that only morse and tap-dance needs this setting, simple tap-hold does not.
- `quick_tap_timeout`: If the same morse/tap-hold key is pressed again within this window after its last release, the tap action fires immediately on press and stays held while the key is held. This lets the OS auto-repeat the tap action instead of triggering the hold action. Disabled by default. Maximum 8191ms (13-bit field).
  - Setting `quick_tap_timeout = "0ms"` explicitly disables quick-tap for that profile, even if a non-zero global default is configured. This lets you opt out on a per-profile basis. Omitting the field entirely causes the profile to inherit the global default.
  - A re-press within the window resolves as a tap even if a `double_tap` action is configured, so double-tapping faster than `quick_tap_timeout` produces two taps instead of the `double_tap` action.

#### Default profile for Morse/TapDance/TapHold

In the `[behavior.morse]` sub-table you can configure the default profile. If there's no explicit profile applied to a morse key, default profile will be used.

The following are some examples for default profile setting:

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

In the `morse.profiles` sub-table you can define individual key profiles. Each profile has an associated name, which can be referred

- from the tap hold keys in the key map if the third optional parameter is filled:
  - `TH(key-tap, key-hold, <profile_name>)`,
  - `MT(key, modifier, <profile_name>)`,
  - `LT(n, key, <profile_name>)`
- the Morse keys may also have their per key profile overrides by setting the `profile` field.

The following examples are the typical default configurations:

```toml

[behavior.morse.profiles]
# This profile is recommended on the home row, when enable_flow_tap = true, and the hold action activates a layer or acts as a modifier (aka home row mod)
HRM = { unilateral_tap = true, permissive_hold = true, hold_timeout = "250ms", gap_timeout = "250ms" }

# This profile is recommended when the hold action activates a layer or acts as a modifier (without HRM) (for example thumb keys)
FH = { enable_flow_tap = false, hold_on_other_press = true, unilateral_tap = false, hold_timeout = "200ms", gap_timeout = "200ms" }

# This profile is recommended for "real" morse keys
MRZ = { normal_mode = true, unilateral_tap = false, hold_timeout = "200ms", gap_timeout = "200ms" }
```

Then you can reference the profile in layer config:

```toml
[[keymap.layer]]
keys = """
MT(A, LShift, HRM)
LT(1, A, FH)
TH(A, B, MRZ)
"""
```

### Global Configuration Limits

The following parameters in the `[rmk]` section control the resource allocation for the Morse feature:

- `max_morses`: The maximum number of Morse key you can create. (Default: 8, Range: 0-255)
- `max_morse_profiles`: The capacity of the named profile table in `[behavior.morse.profiles]`. (Default: 16, Range: 0-255)
- `max_patterns_per_key`: The maximum number of individual patterns (like ".-") or actions that a single Morse key can contain. (Default: 8, Range: 4-32)

```toml
[rmk]
max_morses = 10  # To support up to 10 morse keys
max_patterns_per_key = 32  # To support up to 32 morse patterns per morse key
```

Note that the Vial-style method (using `tap`, `hold`, `hold_after_tap`, `double_tap`) needs at least 4 patterns. RMK raises `max_morses` and `max_patterns_per_key` automatically to fit the morse keys defined in `keyboard.toml`, so set them only to reserve room for keys added later (for example through Vial). A single key cannot hold more than 32 patterns; the build fails above that limit.

::: warning Vial Compatibility
Please note that while the firmware can handle all Morse configurations, Vial can only recognize and edit the four basic Vial-style actions. These correspond to the patterns for single tap (.), hold (-), double tap (..), and hold-after-tap (.-). More complex patterns defined using morse_actions or extended tap_actions will not be visible or editable in Vial.
:::

### Comprehensive Example

Here is a comprehensive example of morse configuration:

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

  # td(1): Modifier key that outputs Shift on hold, Alt on hold after tap,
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

### Using Morse(Tap Dance) in Keymaps

You can use both `Morse` and `TD` to represent a morse key in your keymap, you can reference it by its index (starting from 0):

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

Here `TD(0)`, `TD(1)`, and `TD(2)` reference morse dances by index, and the trailing `PN` in `LT(2, Kc9, PN)` names a morse profile (defined above). `keys` and `map` blocks hold data only.

## Auto Shift

With `[behavior.auto_shift]`, tapping a plain key sends it and holding it sends its shifted variant. By default the held key stays down until you release it, so the host can repeat the shifted character. An active modifier, including a one-shot modifier or a resolved home row mod, skips Auto Shift by default so shortcuts like `Ctrl+C` go out immediately.

```toml
[behavior.auto_shift]
keys = ["Alpha", "Number", "Symbol", "Tab"]     # Optional, default = ["Alpha", "Number", "Symbol"]
profile = "as"                                  # Optional, default = the [behavior.morse] default profile

[behavior.morse.profiles]
as = { hold_timeout = "175ms" }
```

- `keys`: key group to auto shift — built-in groups (`"Alpha"`, `"Number"`, `"Symbol"`, `"Navigation"`, `"LeftHand"`, `"RightHand"`, ...), keycode names or aliases (`"Tab"`, `"Enter"`, `"Space"`, ...), or matrix positions (`"(row, col)"`). Only plain keyboard keys are rewritten; modifiers, mouse keys, consumer/system keys, and composite actions are skipped even when matched by a hand or position entry. To leave out a single key from a group, list the keys you want instead of the group name, or give that key a different action in the keymap.
- `profile`: the [morse profile](#profile) whose `hold_timeout` decides between tap and shifted. All other profile settings apply too: `quick_tap_timeout` lets a fast re-press repeat the unshifted key, and the decision mode is the same as for any tap-hold key (Normal mode by default: a tap resolves when the key is released, so an interrupting non-morse key goes out first). If you enable `enable_flow_tap` globally for home row mods, give auto shift its own profile with `enable_flow_tap = false`; otherwise fast typing always resolves as a tap and the shifted variant becomes unreachable mid-word.

The keycodes `AutoShiftOn`, `AutoShiftOff` and `AutoShiftToggle` switch the feature at runtime. Vial's *QMK Settings → Auto Shift* tab also controls the built-in `Alpha`, `Number`, and `Symbol` groups and preserves the other groups and custom items. **Enable for modifiers** allows Auto Shift with a modifier held. **Enable keyrepeat** allows quick-tap repeat when the profile has a quick-tap timeout and lets the host repeat a held shifted key. **Disable keyrepeat when timeout is exceeded** sends the shifted key once at the hold threshold and still allows quick-tap repeat.

Rynk's behavior config exposes the switch and full `KeyGroup`. Runtime changes persist when storage is enabled. The profile is fixed at build time. Combos match and output the keymap actions directly. Exclude a fork's trigger from Auto Shift's `keys` to let the fork evaluate every press of that trigger.

This differs from QMK's Auto Shift in one way: QMK sends the pending key as soon as another key is pressed; RMK (like a ZMK `tap-preferred` hold-tap) waits for the key's own release or timeout, so the order of a fast roll into a non-auto-shift key follows the tap-hold rules of the selected profile.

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

::: warning
Prefer a dedicated layer that is not bound to any manual keys (like `MO` or `TG`). The auto-mouse task releases its ownership when keyboard-driven changes deactivate the layer, so transient overlap is handled cleanly. Layer state is still a single boolean, however, so pressing `TG(target_layer)` while auto-mouse is active toggles the layer off instead of pinning it on.

Entries that share the same `target_layer` cooperate: the layer stays active until the last device stops moving, so per-device `timeout`/`threshold` differences on a shared layer are safe.
:::

::: warning Limitation: keys that cannot be classified

Some keys cannot be classified; they never trigger immediate deactivation (only `timeout` clears the layer) and extend the deadline when `reset_timeout_on_key` is set:

- **Keys that emit no keycode**: layer keys (`MO`, `TG`, `TO`, `DF`, `TT`, `LM`, ...), one-shot modifiers/layers (`OSM`, `OSL`), user keys, and keyboard control keys (bootloader, reboot, ...).
- **Macros**: keycodes emitted while a macro runs bypass action resolution; the trigger key itself is also unclassifiable.
- **`Again` / `Repeat`**: the repeated keycode is unknown at classification time.
- **`GraveEscape`**: resolves to Escape or Grave after classification.

:::

::: note Event Configuration

- **Subscriber Slots**: Increment `[event.pointing].subs` and `[event.layer_change].subs` by `1` each in your `keyboard.toml` to reserve slots for this task. `[event.action].subs` is reserved automatically whenever `[rmk].max_auto_mouse_layers` is non-zero. See [Event Configuration](./event.md).
- **Buffer Size**: If pointing events are dropped under high-frequency input, increase `[event.pointing].channel_size` (default `8`). `[event.layer_change].channel_size` defaults to `1` and only needs raising if you burst many layer changes faster than subscribers consume them.
  :::

::: note Rust API
Configure the layer via `BehaviorConfig` and run the helper future alongside your other keyboard tasks. Subscriber slots are resolved from `keyboard.toml`'s `[event]` section at build time, so point `KEYBOARD_TOML_PATH` (set in `.cargo/config.toml`) to a `keyboard.toml` and increment `[event.pointing].subs` and `[event.layer_change].subs` by `1` there as well. `[event.action].subs` is reserved automatically when `[rmk].max_auto_mouse_layers` is non-zero.

The number of entries defaults to `2` without a `keyboard.toml`; with one it is auto-derived from `[[behavior.auto_mouse_layer]]` (`0` when absent), so set `[rmk].max_auto_mouse_layers` explicitly to override.

The TOML `deactivate_except` list becomes `AutoMouseLayerConfig::deactivate_except`, a `&'static KeyGroup` (defaulting to `KeyGroup::mouse()`), in the Rust API. Custom actions and positions are limited by `[rmk].max_key_group_items` (default `16`, maximum `32`); built-in groups do not count toward this limit. With Vial or Rynk enabled, custom items are stored in a shared pool of `[rmk].key_group_pool_size` entries (3 bytes each), and each non-empty group uses one extra entry. By default the pool fits a full group for every entry plus Auto Shift: `(max_auto_mouse_layers + 1) × (max_key_group_items + 1)`.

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
let mut auto_mouse_layer = rmk::AutoMouseLayerRunner::new(&keymap);
run_all!(
    matrix,
    keyboard,
    // ...other runnables
    auto_mouse_layer,
).await;
```

:::
