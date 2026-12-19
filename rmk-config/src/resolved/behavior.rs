use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StickyKeyReleaseMode {
    pub other_key_press: bool,
    pub other_key_release: bool,
    pub layer_enter: bool,
    pub layer_exit: bool,
    pub double_tap: bool,
}

impl StickyKeyReleaseMode {
    pub const OTHER_KEY_PRESS: Self = Self {
        other_key_press: true,
        ..Self::default_const()
    };
    pub const OTHER_KEY_RELEASE: Self = Self {
        other_key_release: true,
        ..Self::default_const()
    };
    pub const LAYER_ENTER: Self = Self {
        layer_enter: true,
        ..Self::default_const()
    };
    pub const LAYER_EXIT: Self = Self {
        layer_exit: true,
        ..Self::default_const()
    };
    pub const DOUBLE_TAP: Self = Self {
        double_tap: true,
        ..Self::default_const()
    };

    const fn default_const() -> Self {
        Self {
            other_key_press: false,
            other_key_release: false,
            layer_enter: false,
            layer_exit: false,
            double_tap: false,
        }
    }

    pub const fn into_bits(self) -> u8 {
        (self.other_key_press as u8)
            | ((self.other_key_release as u8) << 1)
            | ((self.layer_enter as u8) << 2)
            | ((self.layer_exit as u8) << 3)
            | ((self.double_tap as u8) << 4)
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        let mut mode = Self::default();
        for part in value.split('|').map(str::trim).filter(|part| !part.is_empty()) {
            match part {
                "other_key_press" => mode.other_key_press = true,
                "other_key_release" => mode.other_key_release = true,
                "layer_enter" => mode.layer_enter = true,
                "layer_exit" => mode.layer_exit = true,
                "double_tap" => mode.double_tap = true,
                _ => {
                    return Err(format!(
                        "unknown Sticky Key release_mode `{part}`; expected other_key_press, other_key_release, layer_enter, layer_exit, or double_tap"
                    ));
                }
            }
        }
        if mode == Self::default() {
            return Err("Sticky Key release_mode must contain at least one trigger".to_string());
        }
        Ok(mode)
    }
}

pub struct StickyKeyConfig {
    pub timeout_ms: Option<u64>,
    pub activate_on_keypress: Option<bool>,
    pub release_after_hold_ms: Option<u64>,
    pub max_repeat: Option<u16>,
    pub release_mode: Option<StickyKeyReleaseMode>,
    pub profiles: HashMap<String, StickyKeyProfile>,
}

#[derive(Clone, Debug, Default)]
pub struct StickyKeyProfile {
    pub timeout_ms: Option<u64>,
    pub activate_on_keypress: Option<bool>,
    pub release_after_hold_ms: Option<u64>,
    pub max_repeat: Option<u16>,
    pub release_mode: Option<StickyKeyReleaseMode>,
}

/// Resolved behavioral configuration.
pub struct Behavior {
    pub mouse_key: Option<MouseKey>,
    pub tri_layer: Option<[u8; 3]>,
    pub one_shot_timeout_ms: Option<u64>,
    pub one_shot_modifiers: OneShot,
    pub combos: Option<Combos>,
    pub macros: Option<Macros>,
    pub forks: Option<Forks>,
    pub morse: Option<Morse>,
    pub sticky_key: Option<StickyKeyConfig>,
    pub auto_mouse_layer: Vec<AutoMouseLayer>,
}

/// Per-keyboard overrides. Omitted fields inherit the firmware's mouse-key defaults.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MouseKey {
    pub initial_speed: Option<u16>,
    pub max_speed: Option<u16>,
    #[serde(default, rename = "acceleration_time", deserialize_with = "mouse_acceleration_time")]
    pub acceleration_time_ms: Option<u16>,
    pub scroll_speed: Option<u16>,
}

fn mouse_acceleration_time<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<u16>, D::Error> {
    let ms = <crate::DurationMillis as serde::Deserialize>::deserialize(de)?.0;
    u16::try_from(ms)
        .map(Some)
        .map_err(|_| serde::de::Error::custom("behavior.mouse_key.acceleration_time must be at most 65535ms"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyGroupItem {
    Action(String),
    Pos { row: u8, col: u8 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyGroup {
    pub builtins: Vec<&'static str>,
    pub items: Vec<KeyGroupItem>,
}

pub struct AutoMouseLayer {
    pub device_id: Option<u8>,
    pub target_layer: u8,
    pub timeout_ms: u64,
    pub threshold: u16,
    pub deactivate_on_key: bool,
    pub deactivate_except: KeyGroup,
    pub reset_timeout_on_key: bool,
}

/// Maps a case-insensitive built-in group name to its `BuiltinKeyGroup` constant.
fn parse_builtin_key_group(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "alpha" => Some("ALPHA"),
        "number" => Some("NUMBER"),
        "symbol" => Some("SYMBOL"),
        "navigation" => Some("NAVIGATION"),
        "modifier" => Some("MODIFIER"),
        "media" => Some("MEDIA"),
        "mouse" => Some("MOUSE"),
        "left_hand" | "lefthand" => Some("LEFT_HAND"),
        "right_hand" | "righthand" => Some("RIGHT_HAND"),
        _ => None,
    }
}

/// Parses a matrix coordinate formatted as `(row, col)`.
fn parse_key_pos(s: &str) -> Option<(u8, u8)> {
    let inner = s.trim().strip_prefix('(')?.strip_suffix(')')?;
    let (row_s, col_s) = inner.split_once(',')?;
    if col_s.contains(',') {
        return None;
    }
    let row = row_s.trim().parse::<u8>().ok()?;
    let col = col_s.trim().parse::<u8>().ok()?;
    Some((row, col))
}

/// Default idle timeout (in milliseconds) for [`AutoMouseLayer`] when not specified in `keyboard.toml`.
pub const DEFAULT_AUTO_MOUSE_LAYER_TIMEOUT_MS: u64 = 500;

/// Default motion threshold for [`AutoMouseLayer`] when not specified.
pub const DEFAULT_AUTO_MOUSE_LAYER_THRESHOLD: u16 = 1;

/// Fallback for `max_auto_mouse_layers` when no `keyboard.toml` is loaded.
pub const DEFAULT_MAX_AUTO_MOUSE_LAYERS: usize = 2;

pub type OneShot = crate::OneShotModifiersConfig;

pub struct Combos {
    pub combos: Vec<Combo>,
    pub timeout_ms: Option<u64>,
    pub prior_idle_time_ms: Option<u64>,
}

pub struct Combo {
    pub actions: Vec<String>,
    pub output: String,
    pub layer: Option<u8>,
}

pub struct Macros {
    pub macros: Vec<Macro>,
}

pub struct Macro {
    pub operations: Vec<MacroOperation>,
}

/// Resolved macro operation — all durations are plain milliseconds.
#[derive(Clone, Debug)]
pub enum MacroOperation {
    Tap { keycode: String },
    Down { keycode: String },
    Up { keycode: String },
    Delay { duration_ms: u64 },
    Text { text: String },
    PauseForRelease,
}

pub struct Forks {
    pub forks: Vec<Fork>,
}

pub struct Fork {
    pub trigger: String,
    pub negative_output: Option<String>,
    pub positive_output: String,
    pub match_any: Option<String>,
    pub match_none: Option<String>,
    pub kept_modifiers: Option<String>,
    pub bindable: bool,
    pub layers: u32,
}

pub struct Morse {
    pub enable_flow_tap: bool,
    pub prior_idle_time_ms: u64,
    pub default_profile: MorseProfile,
    pub profiles: HashMap<String, MorseProfile>,
    pub morses: Vec<MorseKey>,
}

#[derive(Clone)]
pub struct MorseProfile {
    pub enable_flow_tap: Option<bool>,
    pub unilateral_tap: Option<bool>,
    pub permissive_hold: bool,
    pub hold_on_other_press: bool,
    pub normal_mode: bool,
    pub hold_timeout_ms: Option<u64>,
    pub gap_timeout_ms: Option<u64>,
    pub quick_tap_timeout_ms: Option<u64>,
}

pub struct MorseKey {
    pub profile: Option<String>,
    pub tap: Option<String>,
    pub hold: Option<String>,
    pub hold_after_tap: Option<String>,
    pub double_tap: Option<String>,
    pub tap_actions: Option<Vec<String>>,
    pub hold_actions: Option<Vec<String>>,
    pub morse_actions: Option<Vec<MorseActionPair>>,
}

pub struct MorseActionPair {
    pub pattern: String,
    pub action: String,
}

impl crate::KeyboardTomlConfig {
    /// Resolve behavioral configuration from TOML config.
    pub fn behavior(&self) -> Result<Behavior, String> {
        let toml_behavior = self.get_behavior_config()?;

        let tri_layer = toml_behavior.tri_layer.map(|t| [t.upper, t.lower, t.adjust]);

        let one_shot_timeout_ms = toml_behavior.one_shot.and_then(|o| o.timeout.map(|t| t.0));

        let combos = toml_behavior.combo.map(|c| Combos {
            combos: c
                .combos
                .into_iter()
                .map(|combo| Combo {
                    actions: combo.actions,
                    output: combo.output,
                    layer: combo.layer,
                })
                .collect(),
            timeout_ms: c.timeout.map(|t| t.0),
            prior_idle_time_ms: c.prior_idle_time.map(|t| t.0),
        });

        let macros = toml_behavior.macros.map(|m| Macros {
            macros: m
                .macros
                .into_iter()
                .map(|mc| Macro {
                    operations: mc.operations.into_iter().map(resolve_macro_operation).collect(),
                })
                .collect(),
        });

        let forks = toml_behavior.fork.map(|f| Forks {
            forks: f
                .forks
                .iter()
                .flat_map(|fork| {
                    let layers = fork.layers.as_ref().map_or(u32::MAX, |layers| {
                        layers.iter().fold(0, |mask, &layer| mask | 1 << layer)
                    });
                    fork.trigger.keys().iter().map(move |trigger| Fork {
                        trigger: trigger.clone(),
                        negative_output: fork.negative_output.clone(),
                        positive_output: fork.positive_output.clone().unwrap_or_else(|| trigger.clone()),
                        match_any: fork.match_any.clone(),
                        match_none: fork.match_none.clone(),
                        kept_modifiers: fork.kept_modifiers.clone(),
                        bindable: fork.bindable,
                        layers,
                    })
                })
                .collect(),
        });

        let morse = toml_behavior.morse.map(|m| {
            let profiles = m
                .profiles
                .as_ref()
                .map(|p| {
                    p.iter()
                        .map(|(name, p)| (name.clone(), resolve_morse_profile(p)))
                        .collect()
                })
                .unwrap_or_default();

            // Seeded rather than left `None` so the switch is stored and read
            // back over Rynk like the profile's other fields.
            let default_profile = MorseProfile {
                enable_flow_tap: Some(m.enable_flow_tap),
                unilateral_tap: m.unilateral_tap,
                permissive_hold: m.permissive_hold,
                hold_on_other_press: m.hold_on_other_press,
                normal_mode: m.normal_mode,
                hold_timeout_ms: Some(m.hold_timeout.as_ref().map(|t| t.0).unwrap_or(250)),
                gap_timeout_ms: Some(m.gap_timeout.as_ref().map(|t| t.0).unwrap_or(250)),
                quick_tap_timeout_ms: m.quick_tap_timeout.as_ref().map(|t| t.0),
            };

            let morses = m
                .morses
                .unwrap_or_default()
                .into_iter()
                .map(|mk| MorseKey {
                    profile: mk.profile,
                    tap: mk.tap,
                    hold: mk.hold,
                    hold_after_tap: mk.hold_after_tap,
                    double_tap: mk.double_tap,
                    tap_actions: mk.tap_actions,
                    hold_actions: mk.hold_actions,
                    morse_actions: mk.morse_actions.map(|pairs| {
                        pairs
                            .into_iter()
                            .map(|p| MorseActionPair {
                                pattern: p.pattern,
                                action: p.action,
                            })
                            .collect()
                    }),
                })
                .collect();

            Morse {
                enable_flow_tap: m.enable_flow_tap,
                prior_idle_time_ms: m.prior_idle_time.map(|t| t.0).unwrap_or(120),
                default_profile,
                profiles,
                morses,
            }
        });

        // Named profiles are interned into the fixed-capacity morse profile
        // table; overflowing it would silently drop profiles at runtime.
        if let Some(m) = &morse
            && m.profiles.len() > self.rmk.max_morse_profiles
        {
            return Err(format!(
                "behavior.morse.profiles defines {} profiles, but `[rmk] max_morse_profiles` is {}. Raise it in keyboard.toml",
                m.profiles.len(),
                self.rmk.max_morse_profiles
            ));
        }

        let sticky_key = toml_behavior
            .sticky_key
            .map(|sticky| -> Result<StickyKeyConfig, String> {
                let parse_profile = |profile: crate::StickyKeyProfile| -> Result<StickyKeyProfile, String> {
                    Ok(StickyKeyProfile {
                        timeout_ms: profile.timeout.map(|timeout| timeout.0),
                        activate_on_keypress: profile.activate_on_keypress,
                        release_after_hold_ms: profile.release_after_hold.map(|duration| duration.0),
                        max_repeat: profile.max_repeat,
                        release_mode: profile
                            .release_mode
                            .as_deref()
                            .map(StickyKeyReleaseMode::parse)
                            .transpose()?,
                    })
                };
                let profiles = sticky
                    .profiles
                    .into_iter()
                    .map(|(name, profile)| parse_profile(profile).map(|profile| (name, profile)))
                    .collect::<Result<HashMap<_, _>, _>>()?;
                Ok(StickyKeyConfig {
                    timeout_ms: sticky.timeout.map(|timeout| timeout.0),
                    activate_on_keypress: sticky.activate_on_keypress,
                    release_after_hold_ms: sticky.release_after_hold.map(|duration| duration.0),
                    max_repeat: sticky.max_repeat,
                    release_mode: sticky
                        .release_mode
                        .as_deref()
                        .map(StickyKeyReleaseMode::parse)
                        .transpose()?,
                    profiles,
                })
            })
            .transpose()?;

        let mut pool_used = 0usize;
        let mut auto_mouse_layer = Vec::new();
        for a in toml_behavior.auto_mouse_layer.unwrap_or_default() {
            let deactivate_except = match a.deactivate_except {
                None => KeyGroup {
                    builtins: vec!["MOUSE"],
                    items: Vec::new(),
                },
                Some(raw_items) => {
                    let mut builtins = Vec::new();
                    let mut items = Vec::new();
                    for raw in raw_items {
                        if let Some(const_name) = parse_builtin_key_group(&raw) {
                            if !builtins.contains(&const_name) {
                                builtins.push(const_name);
                            }
                        } else if raw.trim().starts_with('(') {
                            let Some((row, col)) = parse_key_pos(&raw) else {
                                return Err(format!(
                                    "keyboard.toml: invalid matrix position `{raw}` in [[behavior.auto_mouse_layer]].deactivate_except (expected `(row, col)`)"
                                ));
                            };
                            if let Some(layout) = &self.layout
                                && (row >= layout.rows || col >= layout.cols)
                            {
                                return Err(format!(
                                    "keyboard.toml: [[behavior.auto_mouse_layer]].deactivate_except position ({row}, {col}) is outside the {}x{} matrix",
                                    layout.rows, layout.cols
                                ));
                            }
                            items.push(KeyGroupItem::Pos { row, col });
                        } else {
                            items.push(KeyGroupItem::Action(raw));
                        }
                    }
                    if items.len() > self.rmk.max_key_group_items {
                        return Err(format!(
                            "keyboard.toml: [[behavior.auto_mouse_layer]].deactivate_except has {} custom items, exceeding [rmk] max_key_group_items ({})",
                            items.len(),
                            self.rmk.max_key_group_items
                        ));
                    }
                    // A non-empty group also takes one terminator entry in the shared pool.
                    if !items.is_empty() {
                        pool_used += items.len() + 1;
                    }
                    KeyGroup { builtins, items }
                }
            };
            auto_mouse_layer.push(AutoMouseLayer {
                device_id: a.device_id,
                target_layer: a.target_layer,
                timeout_ms: a.timeout.map(|t| t.0).unwrap_or(DEFAULT_AUTO_MOUSE_LAYER_TIMEOUT_MS),
                threshold: a.threshold.unwrap_or(DEFAULT_AUTO_MOUSE_LAYER_THRESHOLD),
                deactivate_on_key: a.deactivate_on_key,
                deactivate_except,
                reset_timeout_on_key: a.reset_timeout_on_key,
            });
        }
        if let Some(pool_size) = self.rmk.key_group_pool_size
            && pool_used > pool_size
        {
            return Err(format!(
                "keyboard.toml: [[behavior.auto_mouse_layer]].deactivate_except lists need {pool_used} key group pool entries (custom items plus one per non-empty list), exceeding [rmk] key_group_pool_size ({pool_size})"
            ));
        }

        Ok(Behavior {
            mouse_key: toml_behavior.mouse_key,
            tri_layer,
            one_shot_timeout_ms,
            one_shot_modifiers: toml_behavior.one_shot_modifiers,
            combos,
            macros,
            forks,
            morse,
            sticky_key,
            auto_mouse_layer,
        })
    }
}

fn resolve_macro_operation(op: crate::MacroOperation) -> MacroOperation {
    match op {
        crate::MacroOperation::Tap { keycode } => MacroOperation::Tap { keycode },
        crate::MacroOperation::Down { keycode } => MacroOperation::Down { keycode },
        crate::MacroOperation::Up { keycode } => MacroOperation::Up { keycode },
        crate::MacroOperation::Delay { duration } => MacroOperation::Delay {
            duration_ms: duration.0,
        },
        crate::MacroOperation::Text { text } => MacroOperation::Text { text },
        crate::MacroOperation::PauseForRelease => MacroOperation::PauseForRelease,
    }
}

fn resolve_morse_profile(p: &crate::MorseProfile) -> MorseProfile {
    MorseProfile {
        enable_flow_tap: p.enable_flow_tap,
        unilateral_tap: p.unilateral_tap,
        permissive_hold: p.permissive_hold,
        hold_on_other_press: p.hold_on_other_press,
        normal_mode: p.normal_mode,
        hold_timeout_ms: p.hold_timeout.as_ref().map(|t| t.0),
        gap_timeout_ms: p.gap_timeout.as_ref().map(|t| t.0),
        quick_tap_timeout_ms: p.quick_tap_timeout.as_ref().map(|t| t.0),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{KeyGroup, KeyGroupItem, StickyKeyReleaseMode, parse_builtin_key_group, parse_key_pos};
    use crate::{BehaviorConfig, KeyboardTomlConfig};

    #[test]
    fn mouse_key_time_uses_duration_syntax_and_fits_the_firmware_type() {
        let config: KeyboardTomlConfig = toml::from_str("[behavior.mouse_key]\nacceleration_time = '1s'").unwrap();
        let mouse = config.behavior().unwrap().mouse_key.unwrap();
        assert_eq!(mouse.acceleration_time_ms, Some(1000));
        assert_eq!(mouse.max_speed, None);
        for field in [
            "acceleration_time = '66s'",
            "acceleration_time = '18446744073709552s'",
            "initial_speed = -1",
            "max_speed = 1.5",
            "move_delta = 5",
        ] {
            assert!(
                toml::from_str::<KeyboardTomlConfig>(&format!("[behavior.mouse_key]\n{field}")).is_err(),
                "{field}"
            );
        }
        assert!(toml::from_str::<KeyboardTomlConfig>("[rmk]\nmouse_key_interval = 20").is_err());
    }

    #[test]
    fn morse_profile_enable_flow_tap_resolves_as_override() {
        let toml = r#"
[layout]
rows = 1
cols = 1
map = "(0,0)"

[keymap]
layers = 1

[[keymap.layer]]
keys = "A"

[behavior.morse]
enable_flow_tap = true

[behavior.morse.profiles.flow_on]
enable_flow_tap = true

[behavior.morse.profiles.flow_off]
enable_flow_tap = false

[behavior.morse.profiles.inherit]
hold_timeout = "200ms"
"#;

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("rmk-config-flow-tap-{}-{}.toml", std::process::id(), unique));

        fs::write(&path, toml).unwrap();
        let config = KeyboardTomlConfig::new_from_toml_path_with_event_defaults(&path);
        let _ = fs::remove_file(&path);

        let behavior = config.behavior().unwrap();
        let morse = behavior.morse.unwrap();
        assert!(morse.enable_flow_tap);
        assert_eq!(morse.default_profile.enable_flow_tap, Some(true));
        assert_eq!(morse.profiles["flow_on"].enable_flow_tap, Some(true));
        assert_eq!(morse.profiles["flow_off"].enable_flow_tap, Some(false));
        assert_eq!(morse.profiles["inherit"].enable_flow_tap, None);
    }

    #[test]
    fn morse_profiles_overflowing_max_morse_profiles_is_an_error() {
        let toml = r#"
[rmk]
max_morse_profiles = 1

[layout]
rows = 1
cols = 1
map = "(0,0)"

[keymap]
layers = 1

[[keymap.layer]]
keys = "A"

[behavior.morse.profiles.p1]
hold_timeout = "200ms"

[behavior.morse.profiles.p2]
hold_timeout = "300ms"
"#;

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rmk-config-profile-overflow-{}-{}.toml",
            std::process::id(),
            unique
        ));

        fs::write(&path, toml).unwrap();
        let config = KeyboardTomlConfig::new_from_toml_path_with_event_defaults(&path);
        let _ = fs::remove_file(&path);

        let err = match config.behavior() {
            Ok(_) => panic!("expected the profile-overflow error"),
            Err(e) => e,
        };
        assert!(err.contains("max_morse_profiles"), "unexpected error: {err}");
    }

    /// A two-layer keyboard with the given `forks = [...]` list.
    fn config_with_forks(forks: &str) -> KeyboardTomlConfig {
        let mut config: KeyboardTomlConfig = toml::from_str(
            r#"
[layout]
rows = 1
cols = 1
map = "(0,0)"

[keymap]
layers = 2

[[keymap.layer]]
keys = "A"
"#,
        )
        .unwrap();
        config.behavior = Some(BehaviorConfig {
            fork: Some(toml::from_str(forks).unwrap()),
            ..Default::default()
        });
        config
    }

    #[test]
    fn fork_layers_resolve_to_a_mask() {
        let config = config_with_forks(
            r#"forks = [
              { trigger = "A", positive_output = "B", negative_output = "A", layers = [1], match_any = "LShift" },
              { trigger = "A", positive_output = "B", negative_output = "A", match_any = "LShift" },
            ]"#,
        );

        let forks = config.behavior().unwrap().forks.unwrap().forks;
        assert_eq!(forks[0].layers, 0b10);
        assert_eq!(forks[1].layers, u32::MAX);
    }

    #[test]
    fn invalid_fork_layers_are_errors() {
        for (forks, message) in [
            (
                r#"forks = [{ trigger = "A", positive_output = "B", negative_output = "A", layers = [], match_any = "LShift" }]"#,
                "layers list",
            ),
            (
                r#"forks = [{ trigger = "A", positive_output = "B", negative_output = "A", layers = [2], match_any = "LShift" }]"#,
                "must be below",
            ),
        ] {
            let err = config_with_forks(forks).behavior().err().unwrap();
            assert!(err.contains(message), "unexpected error: {err}");
        }
    }

    #[test]
    fn fork_trigger_list_expands() {
        let config = config_with_forks(
            r#"forks = [
              { trigger = ["A", "B"], match_any = "LShift" },
              { trigger = "C", positive_output = "D", negative_output = "E", match_any = "LShift" },
            ]"#,
        );

        let forks = config.behavior().unwrap().forks.unwrap().forks;
        assert_eq!(forks.len(), 3);
        for (fork, key) in forks.iter().zip(["A", "B"]) {
            assert_eq!(fork.trigger, key);
            assert_eq!(fork.positive_output, key);
            assert_eq!(fork.negative_output, None);
        }
        assert_eq!(forks[2].positive_output, "D");
        assert_eq!(forks[2].negative_output.as_deref(), Some("E"));
    }

    #[test]
    fn invalid_fork_trigger_lists_are_errors() {
        let err = config_with_forks(r#"forks = [{ trigger = [], match_any = "LShift" }]"#)
            .behavior()
            .err()
            .unwrap();
        assert!(err.contains("trigger list"), "unexpected error: {err}");

        let mut config = config_with_forks(r#"forks = [{ trigger = ["A", "B"], match_any = "LShift" }]"#);
        config.rmk.max_forks = 1;
        let err = config.behavior().err().unwrap();
        assert!(err.contains("max_forks"), "unexpected error: {err}");
    }

    #[test]
    fn sticky_profiles_and_release_modes_resolve() {
        let config: KeyboardTomlConfig = toml::from_str(
            r#"
[behavior.sticky_key]
release_after_hold = "300ms"
release_mode = "other_key_release | layer_exit | double_tap"

[behavior.sticky_key.profiles.alt_tab]
timeout = "5s"
release_after_hold = "500ms"
release_mode = "other_key_press | layer_enter"
"#,
        )
        .unwrap();

        let sticky = config.behavior().unwrap().sticky_key.unwrap();
        assert_eq!(sticky.timeout_ms, None);
        assert_eq!(sticky.release_after_hold_ms, Some(300));
        assert_eq!(
            sticky.release_mode.unwrap().into_bits(),
            StickyKeyReleaseMode::OTHER_KEY_RELEASE.into_bits()
                | StickyKeyReleaseMode::LAYER_EXIT.into_bits()
                | StickyKeyReleaseMode::DOUBLE_TAP.into_bits()
        );
        let alt_tab = &sticky.profiles["alt_tab"];
        assert_eq!(alt_tab.timeout_ms, Some(5000));
        assert_eq!(alt_tab.release_after_hold_ms, Some(500));
        assert_eq!(
            alt_tab.release_mode.unwrap().into_bits(),
            StickyKeyReleaseMode::OTHER_KEY_PRESS.into_bits() | StickyKeyReleaseMode::LAYER_ENTER.into_bits()
        );
    }

    #[test]
    fn key_group_helpers_parse_builtins_and_positions() {
        assert_eq!(parse_builtin_key_group("Alpha"), Some("ALPHA"));
        assert_eq!(parse_builtin_key_group("left_hand"), Some("LEFT_HAND"));
        assert_eq!(parse_builtin_key_group("RightHand"), Some("RIGHT_HAND"));
        assert_eq!(parse_builtin_key_group("navigation"), Some("NAVIGATION"));
        assert_eq!(parse_builtin_key_group("A"), None);

        assert_eq!(parse_key_pos("(3, 2)"), Some((3, 2)));
        assert_eq!(parse_key_pos("( 0 , 15 )"), Some((0, 15)));
        assert_eq!(parse_key_pos("(3, 2, 1)"), None);
        assert_eq!(parse_key_pos("(256, 0)"), None);
        assert_eq!(parse_key_pos("A"), None);
    }

    #[test]
    fn auto_mouse_layer_deactivate_except_accepts_key_group_items_and_defaults() {
        let toml = r#"
[rmk]
max_auto_mouse_layers = 3

[keymap]
layers = 3

[layout]
rows = 4
cols = 4
map = "(0,0)"

[event.action]
channel_size = 16
pubs = 1
subs = 1

[[behavior.auto_mouse_layer]]
device_id = 1
target_layer = 1
deactivate_on_key = true
deactivate_except = ["Mouse", "LeftHand", "LCtrl", "MO(2)", "(3, 2)"]

[[behavior.auto_mouse_layer]]
device_id = 2
target_layer = 2
deactivate_on_key = true

[[behavior.auto_mouse_layer]]
target_layer = 2
deactivate_on_key = true
deactivate_except = []
"#;
        let config: KeyboardTomlConfig = toml::from_str(toml).unwrap();
        let entries = config.behavior().unwrap().auto_mouse_layer;
        assert_eq!(entries.len(), 3);
        assert!(entries[0].deactivate_on_key);
        assert_eq!(
            entries[0].deactivate_except,
            KeyGroup {
                builtins: vec!["MOUSE", "LEFT_HAND"],
                items: vec![
                    KeyGroupItem::Action("LCtrl".into()),
                    KeyGroupItem::Action("MO(2)".into()),
                    KeyGroupItem::Pos { row: 3, col: 2 },
                ],
            }
        );
        assert_eq!(
            entries[1].deactivate_except,
            KeyGroup {
                builtins: vec!["MOUSE"],
                items: vec![],
            }
        );
        assert_eq!(entries[2].deactivate_except, KeyGroup::default());
    }

    #[test]
    fn auto_mouse_layer_rejects_out_of_bounds_key_pos() {
        let toml = "[keymap]\nlayers = 2\n[layout]\nrows = 2\ncols = 2\nmap = \"(0,0)\"\n[event.action]\nchannel_size = 16\npubs = 1\nsubs = 1\n[[behavior.auto_mouse_layer]]\ntarget_layer = 1\ndeactivate_on_key = true\ndeactivate_except = [\"(5, 0)\"]\n";
        let err = toml::from_str::<KeyboardTomlConfig>(toml)
            .unwrap()
            .behavior()
            .err()
            .unwrap();
        assert!(err.contains("outside the 2x2 matrix"), "unexpected error: {err}");
    }

    #[test]
    fn auto_mouse_layer_rejects_groups_exceeding_the_key_group_pool() {
        let toml = |pool: usize| {
            format!(
                "[rmk]\nkey_group_pool_size = {pool}\n[keymap]\nlayers = 2\n[[behavior.auto_mouse_layer]]\ntarget_layer = 1\ndeactivate_except = [\"Mouse\", \"LCtrl\", \"LShift\"]\n"
            )
        };
        // Two custom items plus the terminator need three entries.
        let config: KeyboardTomlConfig = toml::from_str(&toml(3)).unwrap();
        assert!(config.behavior().is_ok());
        let config: KeyboardTomlConfig = toml::from_str(&toml(2)).unwrap();
        let err = config.behavior().err().unwrap();
        assert!(err.contains("key_group_pool_size (2)"), "unexpected error: {err}");
    }
}
