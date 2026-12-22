use std::collections::{BTreeMap, HashMap};

/// Resolved behavioral configuration.
pub struct Behavior {
    pub mouse_key: Option<MouseKey>,
    pub tri_layer: Option<[u8; 3]>,
    pub sticky_key: StickyKey,
    pub combos: Option<Combos>,
    pub macros: Option<Macros>,
    pub forks: Option<Forks>,
    pub morse: Option<Morse>,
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

/// Default waiting timeout after source release, in milliseconds.
pub const DEFAULT_STICKY_WAIT_TIMEOUT_MS: u16 = 1000;

/// Default hold duration threshold, in milliseconds.
pub const DEFAULT_STICKY_HOLD_TIMEOUT_MS: u16 = 250;

/// Fallback for `max_sticky_profiles` when no `keyboard.toml` is loaded.
pub const DEFAULT_MAX_STICKY_PROFILES: usize = 4;

/// Default number of simultaneously active sticky keys.
pub const DEFAULT_MAX_ACTIVE_STICKIES: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StickyOnKeyReleaseMode {
    None,
    BeforePress,
    AfterPress,
    #[default]
    AfterRelease,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StickyReleaseConditions {
    pub key: StickyOnKeyReleaseMode,
    pub layer_change: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StickyProfile {
    pub release_on: StickyReleaseConditions,
    pub ignore: KeyGroup,
    pub wait_timeout_ms: u16,
    pub hold_timeout_ms: u16,
}

impl Default for StickyProfile {
    fn default() -> Self {
        Self {
            release_on: StickyReleaseConditions::default(),
            ignore: KeyGroup::default(),
            wait_timeout_ms: DEFAULT_STICKY_WAIT_TIMEOUT_MS,
            hold_timeout_ms: DEFAULT_STICKY_HOLD_TIMEOUT_MS,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StickyKey {
    pub default_profile: StickyProfile,
    pub profiles: BTreeMap<String, StickyProfile>,
}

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

        let s = toml_behavior.sticky_key;
        let default_raw = crate::StickyProfile {
            release_on: s.release_on,
            ignore: s.ignore,
            wait_timeout: s.wait_timeout,
            hold_timeout: s.hold_timeout,
        };
        let default_profile =
            self.resolve_sticky_profile(default_raw, &StickyProfile::default(), "[behavior.sticky_key]")?;

        let mut profiles = BTreeMap::new();
        for (name, p) in s.profiles {
            if !is_valid_profile_name(&name) {
                return Err(format!(
                    "keyboard.toml: invalid sticky profile name `{name}` in [behavior.sticky_key.profiles] (must match [A-Za-z_][A-Za-z0-9_]*)"
                ));
            }
            let context = format!("[behavior.sticky_key.profiles.{name}]");
            let resolved = self.resolve_sticky_profile(p, &default_profile, &context)?;
            profiles.insert(name, resolved);
        }

        self.validate_sticky_profile_capacity()?;

        let sticky_key = StickyKey {
            default_profile,
            profiles,
        };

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

        let mut pool_used = 0usize;
        for group in
            core::iter::once(&sticky_key.default_profile.ignore).chain(sticky_key.profiles.values().map(|p| &p.ignore))
        {
            if !group.items.is_empty() {
                pool_used += group.items.len() + 1;
            }
        }
        let mut auto_mouse_layer = Vec::new();
        for a in toml_behavior.auto_mouse_layer.unwrap_or_default() {
            let deactivate_except = match a.deactivate_except {
                None => KeyGroup {
                    builtins: vec!["MOUSE"],
                    items: Vec::new(),
                },
                Some(raw_items) => {
                    let group = self.resolve_key_group(raw_items, "[[behavior.auto_mouse_layer]].deactivate_except")?;
                    // A non-empty group also takes one terminator entry in the shared pool.
                    if !group.items.is_empty() {
                        pool_used += group.items.len() + 1;
                    }
                    group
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
                "keyboard.toml: configured key group lists need {pool_used} key group pool entries (custom items plus one per non-empty list), exceeding [rmk] key_group_pool_size ({pool_size})"
            ));
        }

        Ok(Behavior {
            mouse_key: toml_behavior.mouse_key,
            tri_layer,
            sticky_key,
            combos,
            macros,
            forks,
            morse,
            auto_mouse_layer,
        })
    }

    pub(crate) fn validate_sticky_profile_capacity(&self) -> Result<usize, String> {
        let max_sticky_profiles = self
            .rmk
            .max_sticky_profiles
            .map_or(DEFAULT_MAX_STICKY_PROFILES, usize::from);
        let count = self.behavior.as_ref().map_or(0, |b| b.sticky_key.profiles.len());
        if count > u8::MAX as usize {
            return Err(format!(
                "behavior.sticky_key.profiles defines {count} profiles, exceeding the maximum of {}",
                u8::MAX
            ));
        }
        if count > max_sticky_profiles {
            return Err(format!(
                "behavior.sticky_key.profiles defines {count} profiles, but `[rmk] max_sticky_profiles` is {max_sticky_profiles}. Raise it in keyboard.toml"
            ));
        }
        Ok(max_sticky_profiles)
    }

    fn resolve_sticky_profile(
        &self,
        raw: crate::StickyProfile,
        base: &StickyProfile,
        context: &str,
    ) -> Result<StickyProfile, String> {
        Ok(StickyProfile {
            release_on: match raw.release_on {
                Some(entries) => parse_sticky_release_conditions(&entries, &format!("{context}.release_on"))?,
                None => base.release_on,
            },
            ignore: match raw.ignore {
                Some(items) => self.resolve_key_group(items, &format!("{context}.ignore"))?,
                None => base.ignore.clone(),
            },
            wait_timeout_ms: resolve_sticky_duration(raw.wait_timeout, &format!("{context}.wait_timeout"))?
                .unwrap_or(base.wait_timeout_ms),
            hold_timeout_ms: resolve_sticky_duration(raw.hold_timeout, &format!("{context}.hold_timeout"))?
                .unwrap_or(base.hold_timeout_ms),
        })
    }

    fn resolve_key_group(&self, raw_items: Vec<String>, context: &str) -> Result<KeyGroup, String> {
        let mut builtins = Vec::new();
        let mut items = Vec::new();
        for raw in raw_items {
            let trimmed = raw.trim();
            if let Some(const_name) = parse_builtin_key_group(trimmed) {
                if !builtins.contains(&const_name) {
                    builtins.push(const_name);
                }
            } else if trimmed.starts_with('(') {
                let Some((row, col)) = parse_key_pos(trimmed) else {
                    return Err(format!(
                        "keyboard.toml: invalid matrix position `{raw}` in {context} (expected `(row, col)`)"
                    ));
                };
                if let Some(layout) = &self.layout
                    && (row >= layout.rows || col >= layout.cols)
                {
                    return Err(format!(
                        "keyboard.toml: {context} position ({row}, {col}) is outside the {}x{} matrix",
                        layout.rows, layout.cols
                    ));
                }
                items.push(KeyGroupItem::Pos { row, col });
            } else {
                items.push(KeyGroupItem::Action(trimmed.to_string()));
            }
        }
        if items.len() > self.rmk.max_key_group_items {
            return Err(format!(
                "keyboard.toml: {context} has {} custom items, exceeding [rmk] max_key_group_items ({})",
                items.len(),
                self.rmk.max_key_group_items
            ));
        }
        Ok(KeyGroup { builtins, items })
    }
}

fn resolve_sticky_duration(duration: Option<crate::DurationMillis>, context: &str) -> Result<Option<u16>, String> {
    duration
        .map(|d| {
            u16::try_from(d.0).map_err(|_| format!("keyboard.toml: {context} ({}ms) must be at most 65535ms", d.0))
        })
        .transpose()
}

fn is_valid_profile_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parse_sticky_release_conditions(entries: &[String], context: &str) -> Result<StickyReleaseConditions, String> {
    let mut cond = StickyReleaseConditions {
        key: StickyOnKeyReleaseMode::None,
        layer_change: false,
    };
    for entry in entries {
        let key = match entry.trim() {
            "before_next_press" => Some(StickyOnKeyReleaseMode::BeforePress),
            "after_next_press" => Some(StickyOnKeyReleaseMode::AfterPress),
            "after_next_release" => Some(StickyOnKeyReleaseMode::AfterRelease),
            "layer_change" => {
                cond.layer_change = true;
                None
            }
            other => {
                return Err(format!(
                    "keyboard.toml: unknown release condition `{other}` in {context} (expected one of: before_next_press, after_next_press, after_next_release, layer_change)"
                ));
            }
        };
        if let Some(mode) = key {
            if cond.key != StickyOnKeyReleaseMode::None && cond.key != mode {
                return Err(format!(
                    "keyboard.toml: {context} may specify at most one of before_next_press, after_next_press, after_next_release"
                ));
            }
            cond.key = mode;
        }
    }
    Ok(cond)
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

    use super::{
        KeyGroup, KeyGroupItem, StickyKey, StickyOnKeyReleaseMode, StickyReleaseConditions, parse_builtin_key_group,
        parse_key_pos,
    };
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

    #[test]
    fn sticky_key_resolves_defaults_inheritance_and_key_group_ignore() {
        let parse = |s| toml::from_str::<KeyboardTomlConfig>(s).unwrap().behavior().unwrap();
        let sticky = parse(
            "[layout]\nrows = 2\ncols = 4\nmap = \"(0,0)\"\n\
             [behavior.sticky_key]\nwait_timeout = \"2s\"\nhold_timeout = \"150ms\"\n\
             release_on = [\"after_next_press\"]\nignore = [\"Modifier\", \"Tab\"]\n\
             [behavior.sticky_key.profiles.alt_tab]\nrelease_on = [\"before_next_press\", \"layer_change\"]\n\
             ignore = [\"Tab\", \"WM(Tab, LShift)\", \"(1, 2)\"]\nwait_timeout = \"0ms\"\n\
             [behavior.sticky_key.profiles.inherit]\nhold_timeout = \"0ms\"\n\
             [behavior.sticky_key.profiles.clear_ignore]\nignore = []\n",
        )
        .sticky_key;
        assert_eq!(parse("").sticky_key, StickyKey::default());

        let def = &sticky.default_profile;
        assert_eq!((def.wait_timeout_ms, def.hold_timeout_ms), (2000, 150));
        assert_eq!(def.release_on.key, StickyOnKeyReleaseMode::AfterPress);
        assert!(!def.release_on.layer_change);
        assert_eq!(def.ignore.builtins, ["MODIFIER"]);
        assert_eq!(def.ignore.items, [KeyGroupItem::Action("Tab".into())]);

        let alt = &sticky.profiles["alt_tab"];
        assert_eq!(alt.release_on.key, StickyOnKeyReleaseMode::BeforePress);
        assert!(alt.release_on.layer_change);
        assert_eq!((alt.wait_timeout_ms, alt.hold_timeout_ms), (0, 150));
        assert!(alt.ignore.builtins.is_empty());
        assert_eq!(
            alt.ignore.items,
            [
                KeyGroupItem::Action("Tab".into()),
                KeyGroupItem::Action("WM(Tab, LShift)".into()),
                KeyGroupItem::Pos { row: 1, col: 2 },
            ]
        );

        let inherit = &sticky.profiles["inherit"];
        assert_eq!((inherit.wait_timeout_ms, inherit.hold_timeout_ms), (2000, 0));
        assert_eq!((inherit.release_on, &inherit.ignore), (def.release_on, &def.ignore));
        assert_eq!(sticky.profiles["clear_ignore"].ignore, KeyGroup::default());

        let empty_release = parse("[behavior.sticky_key]\nrelease_on = []\n")
            .sticky_key
            .default_profile
            .release_on;
        assert_eq!(
            empty_release,
            StickyReleaseConditions {
                key: StickyOnKeyReleaseMode::None,
                layer_change: false,
            }
        );

        let trimmed = parse("[behavior.sticky_key]\nignore = [\" Tab \", \" Modifier \", \" (0, 1) \"]\n")
            .sticky_key
            .default_profile
            .ignore;
        assert_eq!(trimmed.builtins, ["MODIFIER"]);
        assert_eq!(
            trimmed.items,
            [KeyGroupItem::Action("Tab".into()), KeyGroupItem::Pos { row: 0, col: 1 }]
        );
    }

    #[test]
    fn sticky_key_rejects_invalid_release_condition_timeout_and_profile_overflow() {
        for (src, expected) in [
            ("[behavior.sticky_key]\nrelease_on = [\"bogus\"]\n", "unknown release"),
            (
                "[behavior.sticky_key]\nrelease_on = [\"before_next_press\", \"after_next_release\"]\n",
                "at most one of",
            ),
            ("[behavior.sticky_key]\nwait_timeout = \"65536ms\"\n", "65535ms"),
            ("[behavior.sticky_key]\nhold_timeout = \"70s\"\n", "65535ms"),
            (
                "[behavior.sticky_key.profiles.\"alt-tab\"]\nwait_timeout = \"500ms\"\n",
                "invalid sticky profile name",
            ),
            (
                "[behavior.sticky_key.profiles.\"1shot\"]\nwait_timeout = \"500ms\"\n",
                "invalid sticky profile name",
            ),
            (
                "[layout]\nrows = 1\ncols = 2\nmap = \"(0,0)\"\n[behavior.sticky_key]\nignore = [\"(1, 0)\"]\n",
                "outside the 1x2 matrix",
            ),
            (
                "[rmk]\nmax_key_group_items = 1\n[behavior.sticky_key]\nignore = [\"Tab\", \"A\"]\n",
                "max_key_group_items",
            ),
            (
                "[rmk]\nmax_sticky_profiles = 1\n[behavior.sticky_key.profiles.a]\nwait_timeout = \"500ms\"\n\
                 [behavior.sticky_key.profiles.b]\nwait_timeout = \"500ms\"\n",
                "max_sticky_profiles",
            ),
        ] {
            let err = toml::from_str::<KeyboardTomlConfig>(src)
                .unwrap()
                .behavior()
                .err()
                .unwrap();
            assert!(err.contains(expected), "unexpected error: {err}");
        }
        let err = toml::from_str::<KeyboardTomlConfig>("[rmk]\nmax_sticky_profiles = 256\n")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("max_sticky_profiles"), "unexpected error: {err}");
    }

    #[test]
    fn sticky_key_rejects_groups_exceeding_the_key_group_pool() {
        let toml = |pool: usize| {
            format!(
                "[rmk]\nkey_group_pool_size = {pool}\n[keymap]\nlayers = 2\n\
                 [[behavior.auto_mouse_layer]]\ntarget_layer = 1\ndeactivate_except = [\"LCtrl\"]\n\
                 [behavior.sticky_key]\nignore = [\"Tab\"]\n\
                 [behavior.sticky_key.profiles.inherit]\nhold_timeout = \"0ms\"\n"
            )
        };
        // Three non-empty lists (auto_mouse + sticky default + inherited named profile) need 2 + 2 + 2 = 6 entries.
        assert!(
            toml::from_str::<KeyboardTomlConfig>(&toml(6))
                .unwrap()
                .behavior()
                .is_ok()
        );
        let err = toml::from_str::<KeyboardTomlConfig>(&toml(5))
            .unwrap()
            .behavior()
            .err()
            .unwrap();
        assert!(err.contains("key_group_pool_size (5)"), "unexpected error: {err}");
    }
}
