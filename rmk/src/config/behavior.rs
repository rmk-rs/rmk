use embassy_time::Duration;
use heapless::Vec;
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::fork::Fork;
use rmk_types::key_group::KeyGroup;
use rmk_types::keyboard_macros::MacroOp;
use rmk_types::morse::{Morse, MorseMode, MorseProfile};

use crate::{
    MAX_AUTO_MOUSE_LAYERS, MAX_COMBOS, MAX_FORKS, MAX_MORSE_PROFILES, MAX_MORSES, MOUSE_KEY_INTERVAL,
    MOUSE_WHEEL_INTERVAL,
};

/// Config for configurable action behavior
#[derive(Debug, Default)]
pub struct BehaviorConfig {
    /// Base layer; restored from flash (`DefaultLayer`) on boot, set at runtime by DF/PDF
    pub default_layer: u8,
    pub tri_layer: Option<[u8; 3]>,
    pub tap: TapConfig,
    pub one_shot: OneShotConfig,
    pub one_shot_modifiers: OneShotModifiersConfig,
    pub combo: CombosConfig,
    pub fork: ForksConfig,
    pub morse: MorsesConfig,
    /// The default macros, `MACRO(i)` runs the `i`th. A host-written macro in
    /// flash replaces its default. Check a hand-written table with
    /// `const _: () = assert!(validate_default_macros(MACROS));`.
    pub keyboard_macros: &'static [&'static [MacroOp]],
    pub mouse_key: MouseKeyConfig,
    pub auto_mouse_layer: Vec<AutoMouseLayerConfig, MAX_AUTO_MOUSE_LAYERS>,
}

/// Config for auto mouse layer behavior
///
/// When a pointing device reports motion above [`AutoMouseLayerConfig::threshold`],
/// the configured [`AutoMouseLayerConfig::target_layer`] is activated. The layer
/// is deactivated once no motion has been reported for [`AutoMouseLayerConfig::timeout`].
///
/// `device_id` selects which pointing device this entry applies to. Multiple
/// entries can be configured; for each incoming [`crate::event::PointingEvent`]
/// the matching entry (or a fallback entry with `device_id == None`) drives the
/// layer state.
#[derive(Clone, Copy, Debug)]
pub struct AutoMouseLayerConfig {
    /// Pointing device id this entry applies to. When `None`, the entry acts as
    /// a fallback for devices not covered by any other entry.
    pub device_id: Option<u8>,
    /// Layer index to activate when pointing-device motion is detected
    pub target_layer: u8,
    /// Idle duration after the last motion before the layer is deactivated
    pub timeout: Duration,
    /// Minimum absolute X/Y axis delta to be considered as motion (must be `>= 1`)
    pub threshold: u16,
    /// When `true`, pressing a key outside [`Self::deactivate_except`] deactivates [`Self::target_layer`] immediately.
    ///
    /// Layer switches, macros, one-shot modifiers, `Again`/`Repeat`, and `GraveEscape`
    /// never trigger deactivation.
    pub deactivate_on_key: bool,
    /// Key group (built-in groups, actions, or matrix positions) spared from deactivation
    /// when [`Self::deactivate_on_key`] is set. Defaults to [`KeyGroup::mouse()`].
    ///
    /// With the `host` feature, the keymap holds the runtime copy and this stays the compiled-in default.
    pub deactivate_except: &'static KeyGroup,
    /// When `true`, key presses that do NOT deactivate [`Self::target_layer`] extend the timeout deadline.
    pub reset_timeout_on_key: bool,
}

impl Default for AutoMouseLayerConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            target_layer: 0,
            timeout: Duration::from_millis(500),
            threshold: 1,
            deactivate_on_key: false,
            deactivate_except: KeyGroup::mouse(),
            reset_timeout_on_key: false,
        }
    }
}

impl AutoMouseLayerConfig {
    pub fn new(device_id: Option<u8>, target_layer: u8, timeout: Duration, threshold: u16) -> Self {
        assert!(threshold >= 1, "AutoMouseLayerConfig::new: threshold must be >= 1");
        assert!(
            timeout >= Duration::from_millis(1),
            "AutoMouseLayerConfig::new: timeout must be at least 1ms"
        );
        Self {
            device_id,
            target_layer,
            timeout,
            threshold,
            ..Self::default()
        }
    }

    /// Enable [`Self::deactivate_on_key`] with `deactivate_except` spared from deactivation.
    pub fn with_deactivate_on_key(mut self, deactivate_except: &'static KeyGroup) -> Self {
        self.deactivate_on_key = true;
        self.deactivate_except = deactivate_except;
        self
    }

    /// Enable [`Self::reset_timeout_on_key`].
    pub fn with_reset_timeout_on_key(mut self) -> Self {
        self.reset_timeout_on_key = true;
        self
    }
}

/// Owned auto-mouse layer entry used by host APIs and flash storage.
#[cfg(feature = "host")]
#[derive(
    Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, postcard::experimental::max_size::MaxSize,
)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct AutoMouseLayer {
    pub(crate) device_id: Option<u8>,
    pub(crate) target_layer: u8,
    pub(crate) timeout_ms: u32,
    pub(crate) threshold: u16,
    pub(crate) deactivate_on_key: bool,
    pub(crate) deactivate_except: KeyGroup,
    pub(crate) reset_timeout_on_key: bool,
}

#[cfg(feature = "host")]
impl AutoMouseLayer {
    pub(crate) fn from_config(cfg: &AutoMouseLayerConfig, deactivate_except: KeyGroup) -> Self {
        Self {
            device_id: cfg.device_id,
            target_layer: cfg.target_layer,
            timeout_ms: cfg.timeout.as_millis() as u32,
            threshold: cfg.threshold,
            deactivate_on_key: cfg.deactivate_on_key,
            deactivate_except,
            reset_timeout_on_key: cfg.reset_timeout_on_key,
        }
    }

    /// Applies scalar settings to `slot`, preserving `slot.deactivate_except` as the compiled-in default.
    pub(crate) fn apply_to(&self, slot: &mut AutoMouseLayerConfig) {
        slot.device_id = self.device_id;
        slot.target_layer = self.target_layer;
        slot.timeout = Duration::from_millis(self.timeout_ms as u64);
        slot.threshold = self.threshold;
        slot.deactivate_on_key = self.deactivate_on_key;
        slot.reset_timeout_on_key = self.reset_timeout_on_key;
    }
}

/// Configurations for tap behavior
#[derive(Clone, Copy, Debug)]
pub struct TapConfig {
    // TODO: Use `Duration` instead?
    pub tap_interval: u16,
    pub tap_capslock_interval: u16,
}

impl Default for TapConfig {
    fn default() -> Self {
        Self {
            tap_interval: 20,
            tap_capslock_interval: 20,
        }
    }
}

/// Configuration for morse, tap dance, tap-hold and home row mods
#[derive(Clone, Debug)]
pub struct MorsesConfig {
    pub enable_flow_tap: bool,
    pub prior_idle_time: Duration, //used only when flow tap is enabled
    pub default_profile: MorseProfile,

    /// Named morse profiles (`[behavior.morse.profiles]`), indexed by
    /// `KeyAction::TapHold(_, _, idx)`. A missing index resolves to the
    /// default profile.
    pub profiles: Vec<MorseProfile, MAX_MORSE_PROFILES>,

    pub morses: Vec<Morse, MAX_MORSES>,
}

impl Default for MorsesConfig {
    fn default() -> Self {
        Self {
            enable_flow_tap: false,
            prior_idle_time: Duration::from_millis(120),
            default_profile: MorseProfile::new(Some(false), Some(MorseMode::Normal), Some(250u16), Some(250u16)),
            profiles: Vec::new(),
            morses: Vec::new(),
        }
    }
}

/// Config for one shot behavior
#[derive(Clone, Copy, Debug)]
pub struct OneShotConfig {
    /// Timeout after which modifiers/layers are canceled/released
    pub timeout: Duration,
}

impl Default for OneShotConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(1),
        }
    }
}
/// Config for one-shot behavior
#[derive(Clone, Copy, Debug, Default)]
pub struct OneShotModifiersConfig {
    /// Should modifiers be active from keypress (sticky modifiers)
    pub activate_on_keypress: bool,
    /// If true, OSM releases on next key press (ZMK skq); if false, on next key release (ZMK skn)
    pub quick_release: bool,
}

/// A combo slot in the board's behavior configuration.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Combo(pub(crate) ComboConfig);

impl Combo {
    pub fn new(config: ComboConfig) -> Self {
        Self(config)
    }

    pub fn empty() -> Self {
        Self(ComboConfig::empty())
    }
}

impl Default for Combo {
    fn default() -> Self {
        Self::empty()
    }
}

/// Config for combo behavior
#[derive(Clone, Debug)]
pub struct CombosConfig {
    pub combos: [Option<Combo>; MAX_COMBOS],
    pub timeout: Duration,
    /// Cooldown after any key press before a combo can start recording.
    /// `None` = no idle check (backward compatible). Equivalent to ZMK `require-prior-idle-ms`.
    pub prior_idle_time: Option<Duration>,
}

impl Default for CombosConfig {
    // Not inlined: the combo table is built on this frame's stack before it is returned,
    // and inlined into an async fn that copy would stay in the task's poll frame.
    #[inline(never)]
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(50),
            combos: core::array::from_fn(|_| None),
            prior_idle_time: None,
        }
    }
}

/// Config for fork behavior
#[derive(Clone, Debug)]
pub struct ForksConfig {
    pub forks: Vec<Fork, MAX_FORKS>,
}

impl Default for ForksConfig {
    fn default() -> Self {
        Self { forks: Vec::new() }
    }
}

/// Config for mouse key behavior
#[derive(Clone, Copy, Debug)]
pub struct MouseKeyConfig {
    // Accelerated mode parameters
    /// Initial delay between pressing a movement key and first cursor movement (in milliseconds)
    pub initial_delay_ms: u16,
    /// Time between subsequent cursor movements in milliseconds
    pub repeat_interval_ms: u16,
    /// Step size for each movement
    pub move_delta: u8,
    /// Maximum cursor speed at which acceleration stops
    pub max_speed: u8,
    /// Number of repeat ticks until maximum cursor speed is reached
    pub ticks_to_max: u8,
    /// Initial delay between pressing a wheel key and first wheel movement (in milliseconds)
    pub wheel_initial_delay_ms: u16,
    /// Time between subsequent wheel movements in milliseconds
    pub wheel_repeat_interval_ms: u16,
    /// Wheel movement step size
    pub wheel_delta: u8,
    /// Maximum wheel speed
    pub wheel_max_speed: u8,
    /// Number of repeat ticks until maximum wheel speed is reached
    pub wheel_ticks_to_max: u8,
    /// Maximum movement distance per report
    pub move_max: u8,
    /// Maximum wheel distance per report
    pub wheel_max: u8,
}

impl Default for MouseKeyConfig {
    fn default() -> Self {
        Self {
            // Optimized values for comfortable and responsive mouse movement
            initial_delay_ms: 100,                          // 100ms initial delay
            repeat_interval_ms: MOUSE_KEY_INTERVAL,         // 20ms between movements
            move_delta: 5,                                  // 5 pixels per movement (~250 px/sec)
            max_speed: 3,                                   // Max speed multiplier (250 -> 750 px/sec)
            ticks_to_max: 50,                               // 50 ticks to max speed (~1s)
            wheel_initial_delay_ms: 100,                    // 100ms initial wheel delay
            wheel_repeat_interval_ms: MOUSE_WHEEL_INTERVAL, // 80ms between wheel movements
            wheel_delta: 1,                                 // 1 wheel unit per movement
            wheel_max_speed: 2,                             // Wheel max speed multiplier
            wheel_ticks_to_max: 40,                         // 40 ticks to max wheel speed (~3.2s)
            move_max: 25,                                   // Maximum movement per report
            wheel_max: 4,                                   // Maximum wheel movement per report
        }
    }
}

impl MouseKeyConfig {
    /// Get the appropriate delay for cursor movement based on repeat count
    pub fn get_movement_delay(&self, repeat_count: u8) -> u16 {
        if repeat_count == 0 {
            self.initial_delay_ms
        } else {
            self.repeat_interval_ms
        }
    }

    /// Get the appropriate delay for wheel movement based on repeat count
    pub fn get_wheel_delay(&self, repeat_count: u8) -> u16 {
        if repeat_count == 0 {
            self.wheel_initial_delay_ms
        } else {
            self.wheel_repeat_interval_ms
        }
    }
}
