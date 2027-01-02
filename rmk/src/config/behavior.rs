use embassy_time::Duration;
use heapless::Vec;
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::constants::{DEFAULT_STICKY_HOLD_TIMEOUT_MS, DEFAULT_STICKY_WAIT_TIMEOUT_MS};
use rmk_types::fork::Fork;
use rmk_types::key_group::KeyGroup;
use rmk_types::keyboard_macros::MacroOp;
use rmk_types::morse::{Morse, MorseMode, MorseProfile};
use rmk_types::sticky::StickyReleaseConditions;

use crate::{MAX_AUTO_MOUSE_LAYERS, MAX_COMBOS, MAX_FORKS, MAX_MORSE_PROFILES, MAX_MORSES, MAX_STICKY_PROFILES};

/// Config for configurable action behavior
#[derive(Debug, Default)]
pub struct BehaviorConfig {
    /// Base layer; restored from flash (`DefaultLayer`) on boot, set at runtime by DF/PDF
    pub default_layer: u8,
    pub tri_layer: Option<[u8; 3]>,
    pub tap: TapConfig,
    pub sticky_key: StickyKeyConfig,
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
    /// Layer switches (including `OSL`), macro trigger keys, user keys, and keyboard
    /// controls never trigger deactivation; resolved actions (including `SK`/`OSM`,
    /// `Again`/`Repeat`, `GraveEscape`, and macro-emitted keycodes) are classified directly.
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

    /// Updates scalar settings on `slot`, preserving `slot.deactivate_except` as the compiled-in default.
    pub(crate) fn update(&self, slot: &mut AutoMouseLayerConfig) {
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

/// Configuration for one sticky key profile.
#[derive(Clone, Copy, Debug)]
pub struct StickyProfile {
    /// Release conditions after source release; the first match wins.
    pub release_on: StickyReleaseConditions,
    /// Key group excluded from consumption and hold detection; presses restart the wait timer.
    ///
    /// With the `rynk` feature, the keymap holds the runtime copy and this stays the compiled-in default.
    pub ignore: Option<&'static KeyGroup>,
    /// Milliseconds to wait after source release; `0` disables expiry.
    pub wait_timeout_ms: u16,
    /// Hold duration in milliseconds that ends the sticky on source release; `0` disables duration check.
    pub hold_timeout_ms: u16,
}

impl Default for StickyProfile {
    fn default() -> Self {
        Self {
            release_on: StickyReleaseConditions::default(),
            ignore: None,
            wait_timeout_ms: DEFAULT_STICKY_WAIT_TIMEOUT_MS,
            hold_timeout_ms: DEFAULT_STICKY_HOLD_TIMEOUT_MS,
        }
    }
}

#[cfg(any(feature = "rynk", all(feature = "host", feature = "storage")))]
impl StickyProfile {
    pub(crate) fn to_sticky_profile(self, ignore: KeyGroup) -> rmk_types::sticky::StickyProfile {
        rmk_types::sticky::StickyProfile {
            release_on: self.release_on,
            ignore,
            wait_timeout_ms: self.wait_timeout_ms,
            hold_timeout_ms: self.hold_timeout_ms,
        }
    }

    /// Updates scalar settings on `self`, preserving `self.ignore` as the compiled-in default.
    pub(crate) fn update_from(&mut self, profile: &rmk_types::sticky::StickyProfile) {
        self.release_on = profile.release_on;
        self.wait_timeout_ms = profile.wait_timeout_ms;
        self.hold_timeout_ms = profile.hold_timeout_ms;
    }
}

/// Configuration for sticky keys (`SK`).
#[derive(Clone, Debug, Default)]
pub struct StickyKeyConfig {
    pub default_profile: StickyProfile,
    /// Named sticky profiles (`[behavior.sticky_key.profiles]`), indexed by
    /// `KeyAction::Sticky(_, idx)`. A missing index resolves to [`Self::default_profile`].
    ///
    /// With the `rynk` feature, free slots are filled with [`StickyProfile::default()`] so a host
    /// can edit them without duplicating the board default; use `STICKY_PROFILE_DEFAULT` (255) for
    /// [`Self::default_profile`].
    pub profiles: Vec<StickyProfile, MAX_STICKY_PROFILES>,
}

impl StickyKeyConfig {
    pub(crate) fn profile(&self, idx: u8) -> &StickyProfile {
        self.profiles.get(idx as usize).unwrap_or(&self.default_profile)
    }

    /// Give every free slot [`StickyProfile::default()`] so a host can edit it.
    #[cfg(feature = "rynk")]
    pub(crate) fn fill_profiles(&mut self) {
        while self.profiles.push(StickyProfile::default()).is_ok() {}
    }

    /// The profile a host addresses at `idx`; only `STICKY_PROFILE_DEFAULT` names the default one.
    #[cfg(feature = "rynk")]
    pub(crate) fn get(&self, idx: u8) -> Option<&StickyProfile> {
        if idx == rmk_types::sticky::STICKY_PROFILE_DEFAULT {
            Some(&self.default_profile)
        } else {
            self.profiles.get(idx as usize)
        }
    }

    /// Mutable counterpart to [`Self::get`].
    #[cfg(feature = "rynk")]
    pub(crate) fn get_mut(&mut self, idx: u8) -> Option<&mut StickyProfile> {
        if idx == rmk_types::sticky::STICKY_PROFILE_DEFAULT {
            Some(&mut self.default_profile)
        } else {
            self.profiles.get_mut(idx as usize)
        }
    }
}

/// Shared empty combo config in `.rodata` for borrowing empty combo slots.
#[cfg(any(feature = "rynk", all(feature = "host", feature = "storage")))]
pub(crate) static EMPTY_COMBO: ComboConfig = ComboConfig::empty();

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

/// Cursor speeds are HID counts per second. Scrolling is measured in wheel units per second.
#[derive(Clone, Copy, Debug)]
pub struct MouseKeyConfig {
    initial_speed: u16,
    max_speed: u16,
    acceleration_time_ms: u16,
    scroll_speed: u16,
}

impl Default for MouseKeyConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl MouseKeyConfig {
    pub const DEFAULT: Self = Self::new(0, 600, 200, 10);

    /// A zero acceleration time selects the maximum speed immediately.
    ///
    /// # Panics
    /// Panics if the maximum or scroll speed is zero, or the initial speed exceeds the maximum.
    pub const fn new(initial_speed: u16, max_speed: u16, acceleration_time_ms: u16, scroll_speed: u16) -> Self {
        core::assert!(max_speed > 0, "behavior.mouse_key.max_speed must be positive");
        core::assert!(
            initial_speed <= max_speed,
            "behavior.mouse_key.initial_speed must not exceed max_speed"
        );
        core::assert!(scroll_speed > 0, "behavior.mouse_key.scroll_speed must be positive");
        Self {
            initial_speed,
            max_speed,
            acceleration_time_ms,
            scroll_speed,
        }
    }

    /// Starting cursor speed in HID counts per second.
    pub const fn initial_speed(&self) -> u16 {
        self.initial_speed
    }

    /// Normal cursor speed after acceleration, in HID counts per second.
    pub const fn max_speed(&self) -> u16 {
        self.max_speed
    }

    /// Duration of the normal cursor ramp in milliseconds.
    pub const fn acceleration_time_ms(&self) -> u16 {
        self.acceleration_time_ms
    }

    /// Normal horizontal and vertical scroll speed in wheel units per second.
    pub const fn scroll_speed(&self) -> u16 {
        self.scroll_speed
    }
}
