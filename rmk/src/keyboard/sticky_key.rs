//! Sticky Key behavior for held [`Action`]s.
//!
//! Every active action uses the same entry lifecycle. Action-specific code is
//! confined to applying and releasing the effect; modifier and layer entries
//! may coexist, while a modified tap key remains deliberately exclusive.

use core::future::Future;

use embassy_time::{Duration, Instant};
use rmk_types::action::Action;
use rmk_types::keycode::{HidKeyCode, KeyCode};
use rmk_types::modifier::ModifierCombination;
use rmk_types::sticky_key::StickyKeyReleaseMode;

use crate::config::StickyKeyHoldDuration;
use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::keyboard::{Keyboard, LastKeyboardModifierReport};
use crate::keymap::{StickyKeyPolicy, StickyKeyShape};

/// Compact representation of an optional [`Instant`] using `u64::MAX` as the
/// absent sentinel so `StickyEntry` avoids a 16-byte `Option<Instant>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OptionalInstant(u64);

const _: [(); core::mem::size_of::<Instant>()] = [(); core::mem::size_of::<OptionalInstant>()];

impl OptionalInstant {
    const NONE: Self = Self(u64::MAX);

    const fn from_option(instant: Option<Instant>) -> Self {
        match instant {
            Some(instant) if instant.as_ticks() != u64::MAX => Self(instant.as_ticks()),
            _ => Self::NONE,
        }
    }

    const fn from_instant(instant: Instant) -> Self {
        Self::from_option(Some(instant))
    }

    const fn instant(self) -> Option<Instant> {
        if self.0 == u64::MAX {
            None
        } else {
            Some(Instant::from_ticks(self.0))
        }
    }
}

fn deadline_from(start: Instant, duration: Duration) -> OptionalInstant {
    if duration == Duration::MAX {
        return OptionalInstant::NONE;
    }
    OptionalInstant::from_option(start.checked_add(duration))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StickyPhase {
    /// One or more physical producers are still down.
    Pressed,
    /// A producer remains down, but its press deadline is absent or consumed.
    /// `StickyEntry::timing_marker` stores the continuous chord's start without scheduling a wake.
    PressDeadlineInactive,
    /// Every producer is up and the effect is armed.
    Latched,
    /// A dispatched press used the latch; its release will consume it.
    AwaitingKeyRelease,
    /// A foreign key was pressed while a producer remained down.
    Held,
    /// The configured key-up release threshold elapsed while a producer remained down.
    HoldQualified,
}

#[derive(Clone, Copy, Debug)]
struct StickyEntry {
    /// Canonical identity of the held action. Effect code derives its shape
    /// from this value instead of parallel modifier/layer/tap-key slots.
    action: Action,
    source: KeyboardEventSource,
    timeout: Duration,
    release_after_hold: StickyKeyHoldDuration,
    release_mode: StickyKeyReleaseMode,
    phase: StickyPhase,
    repeat_count: u16,
    /// Active deadline in `Pressed`/`Latched`, or the chord start while a
    /// physical producer is down and no wakeup is needed.
    timing_marker: OptionalInstant,
    buffered_claim: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhysicalRelease {
    Ignored,
    Latched,
    Released,
}

impl StickyEntry {
    fn new(action: Action, source: KeyboardEventSource, policy: StickyKeyPolicy, pressed_at: Instant) -> Self {
        let (phase, timing_marker) = Self::press_state(policy, pressed_at, pressed_at);
        Self {
            action,
            source,
            timeout: policy.timeout,
            release_after_hold: policy.release_after_hold,
            release_mode: policy.release_mode,
            phase,
            repeat_count: 1,
            timing_marker,
            buffered_claim: false,
        }
    }

    fn is_modifier(&self) -> bool {
        matches!(self.action, Action::Modifier(_))
    }

    fn is_layer(&self) -> bool {
        matches!(self.action, Action::LayerOn(_))
    }

    fn is_tap_key(&self) -> bool {
        matches!(self.action, Action::KeyWithModifier(_, _))
    }

    fn modifiers(&self) -> ModifierCombination {
        match self.action {
            Action::Modifier(modifiers) | Action::KeyWithModifier(_, modifiers) => modifiers,
            _ => ModifierCombination::new(),
        }
    }

    fn layer(&self) -> Option<u8> {
        match self.action {
            Action::LayerOn(layer) => Some(layer),
            _ => None,
        }
    }

    fn add_modifier_producer(
        &mut self,
        effect: &mut StickyModifierEffect,
        modifiers: ModifierCombination,
        source: KeyboardEventSource,
    ) -> ModifierProducerInsert {
        let inserted = effect.begin_press(modifiers, source);
        if inserted == ModifierProducerInsert::Added {
            self.action = Action::Modifier(self.modifiers() | modifiers);
        }
        inserted
    }

    fn on_exact_modifier_release(
        &mut self,
        effect: &mut StickyModifierEffect,
        modifiers: ModifierCombination,
        source: KeyboardEventSource,
    ) -> ModifierProducerRelease {
        let release = effect.on_exact_release(modifiers, source, self.modifiers());
        if let ModifierProducerRelease::Released { new_effective, .. } = release {
            self.action = Action::Modifier(new_effective);
        }
        release
    }

    fn retain_modifier(&mut self, effect: &mut StickyModifierEffect, modifiers: ModifierCombination) {
        effect.retain(modifiers);
        self.action = Action::Modifier(self.modifiers() | modifiers);
    }

    fn deadline(&self) -> Option<Instant> {
        if matches!(self.phase, StickyPhase::Pressed | StickyPhase::Latched) {
            self.timing_marker.instant()
        } else {
            None
        }
    }

    fn press_state(
        policy: StickyKeyPolicy,
        chord_started_at: Instant,
        now: Instant,
    ) -> (StickyPhase, OptionalInstant) {
        let Some(hold_duration) = policy.release_after_hold.duration() else {
            return (
                StickyPhase::PressDeadlineInactive,
                OptionalInstant::from_instant(chord_started_at),
            );
        };

        match deadline_from(chord_started_at, hold_duration).instant() {
            Some(deadline) if deadline > now => (StickyPhase::Pressed, OptionalInstant::from_instant(deadline)),
            Some(_) => (
                StickyPhase::HoldQualified,
                OptionalInstant::from_instant(chord_started_at),
            ),
            None => (
                StickyPhase::PressDeadlineInactive,
                OptionalInstant::from_instant(chord_started_at),
            ),
        }
    }

    fn set_policy(&mut self, policy: StickyKeyPolicy) {
        self.timeout = policy.timeout;
        self.release_after_hold = policy.release_after_hold;
        self.release_mode = policy.release_mode;
    }

    fn begin_press(&mut self, source: KeyboardEventSource, policy: StickyKeyPolicy, pressed_at: Instant) {
        self.source = source;
        self.set_policy(policy);
        (self.phase, self.timing_marker) = Self::press_state(policy, pressed_at, pressed_at);
        self.buffered_claim = false;
    }

    /// Add a producer to the current modifier chord without forgetting how
    /// long the chord has already been held. The latest producer still selects
    /// the policy, but its threshold is measured from the chord's first press.
    fn begin_modifier_press(&mut self, source: KeyboardEventSource, policy: StickyKeyPolicy, pressed_at: Instant) {
        let chord_started_at = match self.phase {
            StickyPhase::Pressed => self
                .timing_marker
                .instant()
                .zip(self.release_after_hold.duration())
                .map(|(deadline, hold_duration)| deadline - hold_duration),
            StickyPhase::PressDeadlineInactive | StickyPhase::HoldQualified => self.timing_marker.instant(),
            StickyPhase::Latched | StickyPhase::AwaitingKeyRelease | StickyPhase::Held => None,
        }
        .unwrap_or(pressed_at);

        self.source = source;
        self.set_policy(policy);
        (self.phase, self.timing_marker) = Self::press_state(policy, chord_started_at, pressed_at);
        self.buffered_claim = false;
    }

    fn begin_repeat(&mut self, source: KeyboardEventSource, policy: StickyKeyPolicy, pressed_at: Instant) -> bool {
        if policy.max_repeat > 0 && self.repeat_count >= policy.max_repeat {
            return false;
        }
        self.repeat_count = self.repeat_count.saturating_add(1);
        self.begin_press(source, policy, pressed_at);
        true
    }

    fn on_physical_release(&mut self, owner: Option<KeyboardEventSource>, now: Instant) -> PhysicalRelease {
        if owner.is_some_and(|owner| owner != self.source) {
            return PhysicalRelease::Ignored;
        }
        match self.phase {
            StickyPhase::Pressed => {
                if self.release_after_hold.duration().is_some()
                    && self.timing_marker.instant().is_some_and(|deadline| deadline <= now)
                {
                    self.phase = StickyPhase::HoldQualified;
                    self.timing_marker = OptionalInstant::NONE;
                    return PhysicalRelease::Released;
                }
                self.phase = StickyPhase::Latched;
                self.timing_marker = deadline_from(now, self.timeout);
                PhysicalRelease::Latched
            }
            StickyPhase::PressDeadlineInactive => {
                self.phase = StickyPhase::Latched;
                self.timing_marker = deadline_from(now, self.timeout);
                PhysicalRelease::Latched
            }
            StickyPhase::Held | StickyPhase::HoldQualified => {
                self.timing_marker = OptionalInstant::NONE;
                PhysicalRelease::Released
            }
            StickyPhase::Latched | StickyPhase::AwaitingKeyRelease => PhysicalRelease::Ignored,
        }
    }

    fn mark_foreign_key(&mut self) {
        if matches!(
            self.phase,
            StickyPhase::Pressed | StickyPhase::PressDeadlineInactive | StickyPhase::HoldQualified
        ) {
            self.phase = StickyPhase::Held;
            self.timing_marker = OptionalInstant::NONE;
        }
    }

    fn trigger_for_key(&self, pressed: bool) -> bool {
        let trigger = if pressed {
            StickyKeyReleaseMode::OTHER_KEY_PRESS
        } else {
            StickyKeyReleaseMode::OTHER_KEY_RELEASE
        };
        self.release_mode.intersects(trigger)
    }

    fn claim_buffered_press(&mut self, source: KeyboardEventSource) {
        if self.phase == StickyPhase::Latched && self.source != source && self.trigger_for_key(true) {
            self.buffered_claim = true;
            self.timing_marker = OptionalInstant::NONE;
        }
    }

    fn finish_buffered_claim(&mut self) {
        if self.buffered_claim {
            self.buffered_claim = false;
            self.timing_marker = deadline_from(Instant::now(), self.timeout);
        }
    }

    fn is_double_tap(&self, source: KeyboardEventSource, policy: StickyKeyPolicy) -> bool {
        matches!(self.phase, StickyPhase::Latched | StickyPhase::AwaitingKeyRelease)
            && self.source == source
            && policy.release_mode.intersects(StickyKeyReleaseMode::DOUBLE_TAP)
    }

    /// A timeout cannot erase a latch whose physical producer is still down:
    /// its later release must still complete the lifecycle.
    fn deadline_disposition(&mut self, now: Instant) -> DeadlineDisposition {
        let Some(deadline) = self.deadline().filter(|deadline| *deadline <= now) else {
            return DeadlineDisposition::Pending;
        };
        if self.phase == StickyPhase::Pressed {
            self.timing_marker = OptionalInstant::from_option(
                self.release_after_hold
                    .duration()
                    .map(|hold_duration| deadline - hold_duration),
            );
            self.phase = StickyPhase::HoldQualified;
            DeadlineDisposition::Deferred
        } else {
            DeadlineDisposition::Release
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadlineDisposition {
    Pending,
    Deferred,
    Release,
}

/// Direct keys and combo outputs share this bound while they are physically
/// held. Eight permits one producer per HID modifier while bounding each active
/// Sticky entry on small MCUs. An overflow press and its later release are both
/// ignored, so they cannot disturb the accepted producers.
const MAX_STICKY_MODIFIER_PRODUCERS: usize = 8;
const MAX_ACTIVE_STICKY_KEYS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
struct ModifierProducer {
    source: KeyboardEventSource,
    modifiers: ModifierCombination,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModifierProducerInsert {
    Added,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModifierProducerRelease {
    Unmatched,
    Released {
        removed: ModifierProducer,
        old_effective: ModifierCombination,
        new_effective: ModifierCombination,
        producers_remain: bool,
    },
}

/// Physical and retained ownership for accumulated Sticky modifiers.
///
/// Producer identities keep late or rejected releases from removing another
/// owner with the same modifier mask. Combo slots provide a stable identity
/// even when different constituent positions trigger press and release.
#[derive(Clone, Copy, Debug, Default)]
struct StickyModifierEffect {
    producers: [Option<ModifierProducer>; MAX_STICKY_MODIFIER_PRODUCERS],
    retained: ModifierCombination,
}

impl StickyModifierEffect {
    fn new(modifiers: ModifierCombination, source: KeyboardEventSource) -> Self {
        let mut producers = [None; MAX_STICKY_MODIFIER_PRODUCERS];
        producers[0] = Some(ModifierProducer { source, modifiers });
        Self {
            producers,
            retained: ModifierCombination::new(),
        }
    }

    fn begin_press(&mut self, modifiers: ModifierCombination, source: KeyboardEventSource) -> ModifierProducerInsert {
        let producer = ModifierProducer { source, modifiers };
        if let Some(slot) = self.producers.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(producer);
            ModifierProducerInsert::Added
        } else {
            warn!(
                "Too many simultaneous Sticky modifier producers; ignoring {:?}",
                producer
            );
            ModifierProducerInsert::Full
        }
    }

    fn retain(&mut self, modifiers: ModifierCombination) {
        self.retained |= modifiers;
    }

    fn effective(&self) -> ModifierCombination {
        self.producers
            .iter()
            .flatten()
            .fold(self.retained, |modifiers, producer| modifiers | producer.modifiers)
    }

    fn release_at(&mut self, index: usize, old_effective: ModifierCombination) -> ModifierProducerRelease {
        let removed = self.producers[index]
            .take()
            .expect("release index must contain a modifier producer");
        let new_effective = self.effective();
        ModifierProducerRelease::Released {
            removed,
            old_effective,
            new_effective,
            producers_remain: self.producers.iter().any(Option::is_some),
        }
    }

    // `StickyEntry::action` caches `old_effective` so the release path does not
    // scan the fixed producer table twice.
    fn on_exact_release(
        &mut self,
        modifiers: ModifierCombination,
        source: KeyboardEventSource,
        old_effective: ModifierCombination,
    ) -> ModifierProducerRelease {
        let exact = ModifierProducer { source, modifiers };
        let Some(index) = self.producers.iter().position(|producer| *producer == Some(exact)) else {
            return ModifierProducerRelease::Unmatched;
        };
        self.release_at(index, old_effective)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct StickyKeyUpdate {
    modifier_consumed: bool,
    modifier_released_by_layer_exit: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StickyKeyPostAction {
    None,
    Release,
}

#[must_use]
enum StickyEffect {
    None,
    Report(LastKeyboardModifierReport),
    Key(HidKeyCode, KeyboardEvent),
}

/// Bounded runtime collection for held actions.
///
/// Two entries preserve the only simultaneous configuration supported by the
/// behavior contract: one accumulated modifier action plus one layer action.
/// Modified tap keys are exclusive and therefore require only one entry.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StickyKeyState {
    active: [Option<StickyEntry>; MAX_ACTIVE_STICKY_KEYS],
    modifier_effect: StickyModifierEffect,
}

impl StickyKeyState {
    fn index_matching(&self, predicate: impl Fn(&StickyEntry) -> bool) -> Option<usize> {
        self.active
            .iter()
            .position(|entry| entry.as_ref().is_some_and(&predicate))
    }

    fn modifier_index(&self) -> Option<usize> {
        self.index_matching(StickyEntry::is_modifier)
    }

    fn layer_index(&self) -> Option<usize> {
        self.index_matching(StickyEntry::is_layer)
    }

    fn tap_key_index(&self) -> Option<usize> {
        self.index_matching(StickyEntry::is_tap_key)
    }

    fn insert(&mut self, entry: StickyEntry) -> Result<usize, StickyEntry> {
        let Some(index) = self.active.iter().position(Option::is_none) else {
            return Err(entry);
        };
        if let Action::Modifier(modifiers) = entry.action {
            self.modifier_effect = StickyModifierEffect::new(modifiers, entry.source);
        }
        self.active[index] = Some(entry);
        Ok(index)
    }

    #[inline(always)]
    fn take(&mut self, index: usize) -> Option<StickyEntry> {
        let entry = self.active[index].take()?;
        if entry.is_modifier() {
            self.modifier_effect = StickyModifierEffect::default();
        }
        Some(entry)
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.active.iter().flatten().filter_map(StickyEntry::deadline).min()
    }

    pub(crate) fn claim_buffered_press(&mut self, event: KeyboardEvent) {
        if !event.pressed {
            return;
        }
        for entry in self.active.iter_mut().flatten() {
            entry.claim_buffered_press(event.source);
        }
    }

    pub(crate) fn finish_buffered_claim(&mut self) {
        for entry in self.active.iter_mut().flatten() {
            entry.finish_buffered_claim();
        }
    }

    fn modifier_releases_on_press(&self) -> bool {
        self.active
            .iter()
            .flatten()
            .find(|entry| entry.is_modifier())
            .is_some_and(|entry| entry.trigger_for_key(true))
    }

    pub(crate) fn modifiers(&self, pressed: bool) -> ModifierCombination {
        let mut modifiers = ModifierCombination::new();
        for entry in self.active.iter().flatten() {
            if entry.is_tap_key() || (entry.is_modifier() && (pressed || entry.phase == StickyPhase::Held)) {
                modifiers |= entry.modifiers();
            }
        }
        modifiers
    }
}

// Each enabled shape returns the same effect future without an async wrapper.
// Const-generic dispatch still omits unconfigured state transitions.
trait ModifierStickyDispatch<const ENABLED: bool> {
    fn dispatch_modifier<const STICKY_LAYER: bool, const STICKY_TAP_KEY: bool>(
        keyboard: &mut Keyboard<'_, ENABLED, STICKY_LAYER, STICKY_TAP_KEY>,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()>;
}

impl ModifierStickyDispatch<true> for () {
    fn dispatch_modifier<const STICKY_LAYER: bool, const STICKY_TAP_KEY: bool>(
        keyboard: &mut Keyboard<'_, true, STICKY_LAYER, STICKY_TAP_KEY>,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()> {
        let policy = keyboard.keymap.sticky_key_profile(profile, StickyKeyShape::PureMod);
        let effect = keyboard.process_modifier_effect(modifiers, policy, event, event_time);
        keyboard.apply_sticky_effect(effect)
    }
}

// Keep the disabled implementations in the same explicit-future form as the
// enabled implementations. This dispatch boundary is flash-sensitive and was
// measured in this form when the unused handlers were eliminated.
#[allow(clippy::manual_async_fn)]
impl ModifierStickyDispatch<false> for () {
    fn dispatch_modifier<const STICKY_LAYER: bool, const STICKY_TAP_KEY: bool>(
        _keyboard: &mut Keyboard<'_, false, STICKY_LAYER, STICKY_TAP_KEY>,
        _modifiers: ModifierCombination,
        _profile: u8,
        _event: KeyboardEvent,
        _event_time: Instant,
    ) -> impl Future<Output = ()> {
        async { warn!("Sticky modifier omitted from this static firmware") }
    }
}

trait LayerStickyDispatch<const ENABLED: bool> {
    fn dispatch_layer<const STICKY_MODIFIER: bool, const STICKY_TAP_KEY: bool>(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, ENABLED, STICKY_TAP_KEY>,
        layer: u8,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()>;
}

impl LayerStickyDispatch<true> for () {
    fn dispatch_layer<const STICKY_MODIFIER: bool, const STICKY_TAP_KEY: bool>(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, true, STICKY_TAP_KEY>,
        layer: u8,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()> {
        let policy = keyboard.keymap.sticky_key_profile(profile, StickyKeyShape::Layer);
        let effect = keyboard.process_layer_effect(layer, policy, event, event_time);
        keyboard.apply_sticky_effect(effect)
    }
}

#[allow(clippy::manual_async_fn)]
impl LayerStickyDispatch<false> for () {
    fn dispatch_layer<const STICKY_MODIFIER: bool, const STICKY_TAP_KEY: bool>(
        _keyboard: &mut Keyboard<'_, STICKY_MODIFIER, false, STICKY_TAP_KEY>,
        _layer: u8,
        _profile: u8,
        _event: KeyboardEvent,
        _event_time: Instant,
    ) -> impl Future<Output = ()> {
        async { warn!("Sticky layer omitted from this static firmware") }
    }
}

trait TapKeyStickyDispatch<const ENABLED: bool> {
    fn dispatch_tap_key<const STICKY_MODIFIER: bool, const STICKY_LAYER: bool>(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, ENABLED>,
        key: HidKeyCode,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()>;
}

impl TapKeyStickyDispatch<true> for () {
    fn dispatch_tap_key<const STICKY_MODIFIER: bool, const STICKY_LAYER: bool>(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, true>,
        key: HidKeyCode,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()> {
        let policy = keyboard.keymap.sticky_key_profile(profile, StickyKeyShape::TapKey);
        let effect = keyboard.process_tap_key_effect(key, modifiers, policy, event, event_time);
        keyboard.apply_sticky_effect(effect)
    }
}

#[allow(clippy::manual_async_fn)]
impl TapKeyStickyDispatch<false> for () {
    fn dispatch_tap_key<const STICKY_MODIFIER: bool, const STICKY_LAYER: bool>(
        _keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, false>,
        _key: HidKeyCode,
        _modifiers: ModifierCombination,
        _profile: u8,
        _event: KeyboardEvent,
        _event_time: Instant,
    ) -> impl Future<Output = ()> {
        async { warn!("Sticky tap key omitted from this static firmware") }
    }
}

/// One internal dispatch bound for the three independently selected shapes.
/// The blanket implementation keeps the public `Keyboard` type usable with
/// default consts while concrete generated builds still monomorphize each
/// effect call independently.
pub(crate) trait StickyKeyDispatch<const STICKY_MODIFIER: bool, const STICKY_LAYER: bool, const STICKY_TAP_KEY: bool> {
    fn modifier(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()>;

    fn layer(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>,
        layer: u8,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()>;

    fn tap_key(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>,
        key: HidKeyCode,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()>;
}

impl<const STICKY_MODIFIER: bool, const STICKY_LAYER: bool, const STICKY_TAP_KEY: bool>
    StickyKeyDispatch<STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY> for ()
where
    (): ModifierStickyDispatch<STICKY_MODIFIER>,
    (): LayerStickyDispatch<STICKY_LAYER>,
    (): TapKeyStickyDispatch<STICKY_TAP_KEY>,
{
    fn modifier(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()> {
        <() as ModifierStickyDispatch<STICKY_MODIFIER>>::dispatch_modifier(
            keyboard, modifiers, profile, event, event_time,
        )
    }

    fn layer(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>,
        layer: u8,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()> {
        <() as LayerStickyDispatch<STICKY_LAYER>>::dispatch_layer(keyboard, layer, profile, event, event_time)
    }

    fn tap_key(
        keyboard: &mut Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>,
        key: HidKeyCode,
        modifiers: ModifierCombination,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> impl Future<Output = ()> {
        <() as TapKeyStickyDispatch<STICKY_TAP_KEY>>::dispatch_tap_key(
            keyboard, key, modifiers, profile, event, event_time,
        )
    }
}

impl<const STICKY_MODIFIER: bool, const STICKY_LAYER: bool, const STICKY_TAP_KEY: bool>
    Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>
{
    pub(crate) async fn process_action_sticky_key(
        &mut self,
        action: Action,
        profile: u8,
        event: KeyboardEvent,
        event_time: Instant,
    ) where
        (): StickyKeyDispatch<STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>,
    {
        if STICKY_TAP_KEY && event.pressed {
            for index in 0..MAX_ACTIVE_STICKY_KEYS {
                let release = self.sticky_key_state.active[index].is_some_and(|entry| match action {
                    Action::Modifier(_) if STICKY_MODIFIER => entry.is_tap_key(),
                    Action::LayerOn(_) if STICKY_LAYER => entry.is_tap_key(),
                    Action::KeyWithModifier(..) => {
                        !entry.is_tap_key() || entry.source != event.source || entry.action != action
                    }
                    _ => false,
                });
                if release {
                    self.release_sticky_entry(index).await;
                }
            }
        }
        match action {
            Action::Modifier(modifiers) => {
                <() as StickyKeyDispatch<STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>>::modifier(
                    self, modifiers, profile, event, event_time,
                )
                .await
            }
            Action::LayerOn(layer) => {
                <() as StickyKeyDispatch<STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>>::layer(
                    self, layer, profile, event, event_time,
                )
                .await
            }
            Action::KeyWithModifier(key, modifiers) => {
                <() as StickyKeyDispatch<STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>>::tap_key(
                    self, key, modifiers, profile, event, event_time,
                )
                .await
            }
            _ => warn!("Unsupported Sticky Key action: {:?}", action),
        }
    }
}

impl<const STICKY_MODIFIER: bool, const STICKY_LAYER: bool, const STICKY_TAP_KEY: bool>
    Keyboard<'_, STICKY_MODIFIER, STICKY_LAYER, STICKY_TAP_KEY>
{
    #[inline(never)]
    fn process_modifier_effect(
        &mut self,
        modifiers: ModifierCombination,
        policy: StickyKeyPolicy,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> StickyEffect {
        let producer_source = event.source;
        if event.pressed {
            let mut modifier_index = self.sticky_key_state.modifier_index();
            if modifier_index.is_some_and(|index| {
                self.sticky_key_state.active[index].is_some_and(|entry| entry.is_double_tap(producer_source, policy))
            }) {
                return self.release_sticky_entry_effect(modifier_index.expect("modifier checked above"));
            }

            if let Some(index) = modifier_index
                && self.sticky_key_state.active[index]
                    .is_some_and(|entry| entry.phase == StickyPhase::AwaitingKeyRelease)
            {
                self.sticky_key_state.take(index);
                modifier_index = None;
            }

            if let Some(index) = modifier_index {
                let entry = self.sticky_key_state.active[index]
                    .as_mut()
                    .expect("modifier index must contain an entry");
                let insertion =
                    entry.add_modifier_producer(&mut self.sticky_key_state.modifier_effect, modifiers, producer_source);
                if insertion == ModifierProducerInsert::Full {
                    return StickyEffect::None;
                }
                entry.begin_modifier_press(producer_source, policy, event_time);
            } else if self
                .sticky_key_state
                .insert(StickyEntry::new(
                    Action::Modifier(modifiers),
                    producer_source,
                    policy,
                    event_time,
                ))
                .is_err()
            {
                warn!("No capacity for Sticky modifier action");
                return StickyEffect::None;
            }
            // Like a modifier key press, this ends earlier `KeyWithModifier` modifiers.
            for k in self.registered.iter_mut().filter(|k| k.keycode != HidKeyCode::No) {
                k.mods = ModifierCombination::new();
            }
            if policy.activate_on_keypress {
                return self.sticky_report_effect(true);
            }
        } else {
            if let Some(index) = self.sticky_key_state.modifier_index() {
                let transition = {
                    let entry = self.sticky_key_state.active[index]
                        .as_mut()
                        .expect("modifier index must contain an entry");
                    entry.on_exact_modifier_release(
                        &mut self.sticky_key_state.modifier_effect,
                        modifiers,
                        producer_source,
                    )
                };
                return self.finish_modifier_producer_release(index, transition, event_time);
            }
        }
        StickyEffect::None
    }

    fn finish_modifier_producer_release(
        &mut self,
        index: usize,
        transition: ModifierProducerRelease,
        event_time: Instant,
    ) -> StickyEffect {
        let ModifierProducerRelease::Released {
            removed,
            old_effective,
            new_effective,
            producers_remain,
        } = transition
        else {
            return StickyEffect::None;
        };

        let mut final_effective = new_effective;
        let mut release_entry = false;
        if !producers_remain {
            let entry = self.sticky_key_state.active[index]
                .as_mut()
                .expect("modifier index must contain an entry");
            match entry.on_physical_release(None, event_time) {
                PhysicalRelease::Latched => {
                    entry.retain_modifier(&mut self.sticky_key_state.modifier_effect, removed.modifiers);
                    // Keep the latch armed, but release its live contribution to an older held key.
                    final_effective = if self.registered.is_empty() {
                        entry.modifiers()
                    } else {
                        new_effective
                    };
                }
                PhysicalRelease::Released => release_entry = true,
                PhysicalRelease::Ignored => {}
            }
        }

        if release_entry {
            self.sticky_key_state.take(index);
            final_effective = ModifierCombination::new();
        }
        let current_non_sticky = self
            .resolve_modifier_breakdown(self.last_modifier_report.pressed_intent)
            .non_sticky;
        // Preserve every unrelated modifier in the last host report.
        let removed_effective = old_effective & !final_effective;
        let removed_from_host = removed_effective & self.last_modifier_report.sticky_contributed & !current_non_sticky;
        if removed_from_host.into_bits() == 0 {
            return StickyEffect::None;
        }
        let mut report = self.last_modifier_report;
        report.modifiers &= !removed_from_host;
        report.sticky_contributed &= !removed_effective;
        StickyEffect::Report(report)
    }

    fn process_layer_effect(
        &mut self,
        layer: u8,
        policy: StickyKeyPolicy,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> StickyEffect {
        let source = event.source;
        if event.pressed {
            if layer as usize >= self.keymap.num_layer() {
                // Keep KeyMap's established diagnostic, but never arm an invalid layer.
                self.keymap.activate_layer(layer);
                return StickyEffect::None;
            }
            let mut layer_events = StickyKeyReleaseMode::new();
            if let Some(index) = self.sticky_key_state.layer_index() {
                let previous = self.sticky_key_state.active[index]
                    .as_ref()
                    .expect("layer index must contain an entry");
                if previous.is_double_tap(source, policy) {
                    return self.release_sticky_entry_effect(index);
                }
                if previous.layer() == Some(layer) {
                    let entered = self.keymap.activate_layer(layer);
                    self.sticky_key_state.active[index]
                        .as_mut()
                        .expect("layer index must contain an entry")
                        .begin_press(source, policy, event_time);
                    return if entered {
                        self.release_other_sticky_on_layer_event_effect(index, StickyKeyReleaseMode::LAYER_ENTER)
                    } else {
                        StickyEffect::None
                    };
                }
                let previous_layer = previous.layer().expect("layer index must contain a layer action");
                self.sticky_key_state.take(index);
                if self.keymap.deactivate_layer_if_active(previous_layer) {
                    layer_events = layer_events.with_layer_exit(true);
                }
            }
            let Ok(new_index) = self
                .sticky_key_state
                .insert(StickyEntry::new(Action::LayerOn(layer), source, policy, event_time))
            else {
                warn!("No capacity for Sticky layer action");
                return StickyEffect::None;
            };
            if self.keymap.activate_layer(layer) {
                layer_events = layer_events.with_layer_enter(true);
            }
            if layer_events.into_bits() != 0 {
                return self.release_other_sticky_on_layer_event_effect(new_index, layer_events);
            }
        } else if let Some(index) = self.sticky_key_state.layer_index() {
            let release = self.sticky_key_state.active[index]
                .as_mut()
                .expect("layer index must contain an entry")
                .on_physical_release(Some(source), event_time)
                == PhysicalRelease::Released;
            if release {
                return self.release_sticky_entry_effect(index);
            }
        }
        StickyEffect::None
    }

    #[inline(never)]
    fn process_tap_key_effect(
        &mut self,
        key: HidKeyCode,
        modifiers: ModifierCombination,
        policy: StickyKeyPolicy,
        event: KeyboardEvent,
        event_time: Instant,
    ) -> StickyEffect {
        let source = event.source;
        let action = Action::KeyWithModifier(key, modifiers);

        if event.pressed {
            if let Some(index) = self.sticky_key_state.tap_key_index() {
                let entry = self.sticky_key_state.active[index]
                    .as_mut()
                    .expect("tap key index must contain an entry");
                if entry.is_double_tap(source, policy) || !entry.begin_repeat(source, policy, event_time) {
                    return self.release_sticky_entry_effect(index);
                }
            } else if self
                .sticky_key_state
                .insert(StickyEntry::new(action, source, policy, event_time))
                .is_err()
            {
                warn!("No capacity for Sticky tap-key action");
                return StickyEffect::None;
            }
            return StickyEffect::Key(key, event);
        } else if let Some(index) = self.sticky_key_state.tap_key_index() {
            let release_physical_key = self.sticky_key_state.active[index].is_some_and(|entry| {
                entry.source == source
                    && matches!(entry.phase, StickyPhase::Pressed | StickyPhase::PressDeadlineInactive)
            });
            if release_physical_key {
                self.sticky_key_state.active[index]
                    .as_mut()
                    .expect("tap key index must contain an entry")
                    .on_physical_release(Some(source), event_time);
                return StickyEffect::Key(key, event);
            }
        }
        StickyEffect::None
    }

    /// Release a tap-key entry around a foreign action at the ordering boundary
    /// required by its policy. Shape checks remain internal to Sticky Key.
    pub(crate) async fn prepare_sticky_key_for_action(
        &mut self,
        action: Action,
        event: KeyboardEvent,
    ) -> StickyKeyPostAction {
        if !STICKY_TAP_KEY {
            return StickyKeyPostAction::None;
        }
        let Some(index) = self.sticky_key_state.tap_key_index() else {
            return StickyKeyPostAction::None;
        };
        let preserves_tap_key = matches!(action, Action::Modifier(_))
            || matches!(action, Action::Key(KeyCode::Hid(key)) if key.is_modifier());
        let releases = self.sticky_key_state.active[index]
            .is_some_and(|entry| !preserves_tap_key && entry.trigger_for_key(event.pressed));
        if releases && event.pressed {
            self.release_sticky_entry(index).await;
            StickyKeyPostAction::None
        } else if releases {
            StickyKeyPostAction::Release
        } else {
            StickyKeyPostAction::None
        }
    }

    pub(crate) async fn finish_sticky_key_after_action(&mut self, post_action: StickyKeyPostAction) {
        if STICKY_TAP_KEY
            && post_action == StickyKeyPostAction::Release
            && let Some(index) = self.sticky_key_state.tap_key_index()
        {
            self.release_sticky_entry(index).await;
        }
    }

    /// Apply a foreign key event uniformly to all active entries.
    fn update_sticky_key(&mut self, event: KeyboardEvent) -> StickyKeyUpdate {
        let mut update = StickyKeyUpdate::default();
        if !(STICKY_MODIFIER || STICKY_LAYER) {
            return update;
        }
        let mut layer_exited = false;

        for index in 0..MAX_ACTIVE_STICKY_KEYS {
            let Some(entry) = self.sticky_key_state.active[index].as_mut() else {
                continue;
            };
            if entry.is_tap_key() {
                continue;
            }
            match entry.phase {
                // Only a press makes a held Sticky Key act as a normal held key. A
                // key pressed before it may be released without changing its state.
                StickyPhase::Pressed | StickyPhase::PressDeadlineInactive | StickyPhase::HoldQualified
                    if event.pressed =>
                {
                    entry.mark_foreign_key()
                }
                StickyPhase::Latched | StickyPhase::AwaitingKeyRelease
                    if entry.trigger_for_key(event.pressed)
                        && (event.pressed || entry.phase == StickyPhase::AwaitingKeyRelease) =>
                {
                    let entry = self.sticky_key_state.take(index).expect("active entry checked above");
                    match entry.action {
                        Action::Modifier(_) if STICKY_MODIFIER => {
                            update.modifier_consumed = true;
                        }
                        Action::LayerOn(layer) if STICKY_LAYER => {
                            layer_exited |= self.keymap.deactivate_layer_if_active(layer);
                        }
                        _ => unreachable!("tap-key and unsupported entries are not foreign-key candidates"),
                    }
                }
                // The press already carries the latched effect and the key's release
                // consumes it, so the timeout must not end it while the key is down.
                StickyPhase::Latched if event.pressed && entry.trigger_for_key(false) => {
                    entry.phase = StickyPhase::AwaitingKeyRelease;
                    entry.timing_marker = OptionalInstant::NONE;
                }
                _ => {}
            }
        }
        if STICKY_MODIFIER
            && layer_exited
            && let Some(index) = self.sticky_key_state.modifier_index()
            && self.sticky_key_state.active[index]
                .is_some_and(|entry| entry.release_mode.intersects(StickyKeyReleaseMode::LAYER_EXIT))
        {
            self.sticky_key_state.take(index);
            update.modifier_released_by_layer_exit = true;
        }
        update
    }

    /// Finish Sticky Key handling after a concrete key report has been sent.
    /// The result tells the caller whether a balancing keyboard report is
    /// needed; modifier/layer/tap-key details remain inside this module.
    pub(crate) fn finish_sticky_key_for_key(&mut self, event: KeyboardEvent, is_basic_keyboard_key: bool) -> bool {
        if !(STICKY_MODIFIER || STICKY_LAYER) {
            return false;
        }
        let modifier_was_host_visible = self.last_modifier_report.sticky_contributed.into_bits() != 0;
        let modifier_releases_on_press = self.sticky_key_state.modifier_releases_on_press();
        let update = self.update_sticky_key(event);

        (is_basic_keyboard_key && event.pressed && modifier_releases_on_press && update.modifier_consumed)
            || (!is_basic_keyboard_key && update.modifier_consumed && modifier_was_host_visible)
            || (update.modifier_released_by_layer_exit && modifier_was_host_visible)
    }

    fn release_other_sticky_on_layer_event_effect(
        &mut self,
        exclude_index: usize,
        event: StickyKeyReleaseMode,
    ) -> StickyEffect {
        for index in 0..MAX_ACTIVE_STICKY_KEYS {
            if index != exclude_index
                && self.sticky_key_state.active[index].is_some_and(|entry| entry.release_mode.intersects(event))
            {
                return self.release_sticky_entry_effect(index);
            }
        }
        StickyEffect::None
    }

    pub(crate) async fn release_sticky_key_on_layer_event(&mut self, event: StickyKeyReleaseMode) {
        if !(STICKY_MODIFIER || STICKY_LAYER || STICKY_TAP_KEY) {
            return;
        }
        for index in 0..MAX_ACTIVE_STICKY_KEYS {
            if self.sticky_key_state.active[index].is_some_and(|entry| entry.release_mode.intersects(event)) {
                self.release_sticky_entry(index).await;
            }
        }
    }

    pub(crate) async fn release_sticky_key_if_active_on_timeout(&mut self) {
        if !(STICKY_MODIFIER || STICKY_LAYER || STICKY_TAP_KEY) {
            return;
        }
        let now = Instant::now();
        for index in 0..MAX_ACTIVE_STICKY_KEYS {
            let release = self.sticky_key_state.active[index]
                .as_mut()
                .is_some_and(|entry| entry.deadline_disposition(now) == DeadlineDisposition::Release);
            if release {
                self.release_sticky_entry(index).await;
            }
        }
    }

    /// Remove one entry and release the concrete device effect it owns.
    async fn release_sticky_entry(&mut self, index: usize) {
        let effect = self.release_sticky_entry_effect(index);
        self.apply_sticky_effect(effect).await;
    }

    fn release_sticky_entry_effect(&mut self, index: usize) -> StickyEffect {
        let Some(entry) = self.sticky_key_state.take(index) else {
            return StickyEffect::None;
        };
        match entry.action {
            Action::Modifier(modifiers) if STICKY_MODIFIER => {
                let current_non_sticky = self
                    .resolve_modifier_breakdown(self.last_modifier_report.pressed_intent)
                    .non_sticky;
                let removed_from_host = modifiers & self.last_modifier_report.sticky_contributed & !current_non_sticky;
                if removed_from_host.into_bits() != 0 {
                    self.sticky_report_effect(false)
                } else {
                    StickyEffect::None
                }
            }
            Action::LayerOn(layer) if STICKY_LAYER => {
                if self.keymap.deactivate_layer_if_active(layer) {
                    self.release_other_sticky_on_layer_event_effect(index, StickyKeyReleaseMode::LAYER_EXIT)
                } else {
                    StickyEffect::None
                }
            }
            Action::KeyWithModifier(key, _) if STICKY_TAP_KEY => {
                if matches!(entry.phase, StickyPhase::Pressed | StickyPhase::PressDeadlineInactive) {
                    StickyEffect::Key(
                        key,
                        KeyboardEvent {
                            pressed: false,
                            source: entry.source,
                        },
                    )
                } else {
                    self.sticky_report_effect(false)
                }
            }
            _ => unreachable!("unsupported action cannot enter Sticky Key state"),
        }
    }

    fn sticky_report_effect(&self, pressed: bool) -> StickyEffect {
        let resolution = self.resolve_modifier_breakdown(pressed);
        StickyEffect::Report(LastKeyboardModifierReport {
            modifiers: resolution.modifiers,
            sticky_contributed: resolution.sticky_contributed,
            pressed_intent: pressed,
        })
    }

    async fn apply_sticky_effect(&mut self, effect: StickyEffect) {
        match effect {
            StickyEffect::None => {}
            StickyEffect::Report(report) => {
                if STICKY_MODIFIER || STICKY_TAP_KEY {
                    self.send_keyboard_report(report.modifiers).await;
                    self.last_modifier_report = report;
                }
            }
            StickyEffect::Key(key, event) => {
                if STICKY_TAP_KEY {
                    self.process_action_key(key, ModifierCombination::new(), event).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_dispatch_set<const MODIFIER: bool, const LAYER: bool, const TAP_KEY: bool>()
    where
        (): StickyKeyDispatch<MODIFIER, LAYER, TAP_KEY>,
    {
    }

    #[test]
    fn maximum_repeat_limit_stops_at_u16_boundary() {
        let mut repeat_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        repeat_policy.max_repeat = u16::MAX;
        let mut entry = StickyEntry::new(
            Action::KeyWithModifier(HidKeyCode::B, ModifierCombination::LGUI),
            direct(0),
            repeat_policy,
            Instant::now(),
        );
        entry.repeat_count = u16::MAX - 1;
        assert!(entry.begin_repeat(direct(0), repeat_policy, Instant::now()));
        assert_eq!(entry.repeat_count, u16::MAX);
        assert!(!entry.begin_repeat(direct(0), repeat_policy, Instant::now()));
        assert_eq!(entry.repeat_count, u16::MAX);

        repeat_policy.max_repeat = 0;
        assert!(entry.begin_repeat(direct(0), repeat_policy, Instant::now()));
        assert_eq!(entry.repeat_count, u16::MAX);
    }

    #[test]
    fn every_sticky_shape_set_has_static_dispatch() {
        assert_dispatch_set::<false, false, false>();
        assert_dispatch_set::<false, false, true>();
        assert_dispatch_set::<false, true, false>();
        assert_dispatch_set::<false, true, true>();
        assert_dispatch_set::<true, false, false>();
        assert_dispatch_set::<true, false, true>();
        assert_dispatch_set::<true, true, false>();
        assert_dispatch_set::<true, true, true>();
    }

    fn direct(col: u8) -> KeyboardEventSource {
        KeyboardEventSource::key_pos(col, 0)
    }

    fn release_producer(
        effect: &mut StickyModifierEffect,
        modifiers: ModifierCombination,
        source: KeyboardEventSource,
    ) -> ModifierProducerRelease {
        effect.on_exact_release(modifiers, source, effect.effective())
    }

    fn policy(release_mode: StickyKeyReleaseMode) -> StickyKeyPolicy {
        StickyKeyPolicy {
            timeout: Duration::from_secs(1),
            activate_on_keypress: false,
            release_after_hold: StickyKeyHoldDuration::DISABLED,
            max_repeat: 0,
            release_mode,
        }
    }

    fn modifier_entry(
        modifiers: ModifierCombination,
        source: KeyboardEventSource,
        policy: StickyKeyPolicy,
        pressed_at: Instant,
    ) -> StickyEntry {
        StickyEntry::new(Action::Modifier(modifiers), source, policy, pressed_at)
    }

    #[test]
    fn modifier_effect_counts_overlapping_physical_producers() {
        let pressed_at = Instant::now();
        let mut latch = modifier_entry(
            ModifierCombination::LCTRL,
            direct(0),
            policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE),
            pressed_at,
        );
        let mut latch_effect = StickyModifierEffect::new(latch.modifiers(), latch.source);
        latch.add_modifier_producer(&mut latch_effect, ModifierCombination::LSHIFT, direct(1));
        latch.begin_modifier_press(direct(1), policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE), pressed_at);

        assert_eq!(
            latch.on_exact_modifier_release(&mut latch_effect, ModifierCombination::LCTRL, direct(0)),
            ModifierProducerRelease::Released {
                removed: ModifierProducer {
                    source: direct(0),
                    modifiers: ModifierCombination::LCTRL,
                },
                old_effective: ModifierCombination::LCTRL | ModifierCombination::LSHIFT,
                new_effective: ModifierCombination::LSHIFT,
                producers_remain: true,
            }
        );
        assert_eq!(latch.phase, StickyPhase::PressDeadlineInactive);
        let final_release = latch.on_exact_modifier_release(&mut latch_effect, ModifierCombination::LSHIFT, direct(1));
        assert!(matches!(
            final_release,
            ModifierProducerRelease::Released {
                new_effective,
                producers_remain: false,
                ..
            } if new_effective == ModifierCombination::new()
        ));
        assert_eq!(
            latch.on_physical_release(None, Instant::now()),
            PhysicalRelease::Latched
        );
        latch.retain_modifier(&mut latch_effect, ModifierCombination::LSHIFT);
        assert_eq!(latch.phase, StickyPhase::Latched);
        assert_eq!(latch.modifiers(), ModifierCombination::LSHIFT);
    }

    #[test]
    fn held_latch_releases_after_last_physical_producer() {
        let pressed_at = Instant::now();
        let mut latch = modifier_entry(
            ModifierCombination::LCTRL,
            direct(0),
            policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE),
            pressed_at,
        );
        let mut latch_effect = StickyModifierEffect::new(latch.modifiers(), latch.source);
        latch.add_modifier_producer(&mut latch_effect, ModifierCombination::LSHIFT, direct(1));
        latch.begin_modifier_press(direct(1), policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE), pressed_at);
        latch.mark_foreign_key();

        assert!(matches!(
            latch.on_exact_modifier_release(&mut latch_effect, ModifierCombination::LCTRL, direct(0)),
            ModifierProducerRelease::Released {
                producers_remain: true,
                ..
            }
        ));
        assert!(matches!(
            latch.on_exact_modifier_release(&mut latch_effect, ModifierCombination::LSHIFT, direct(1)),
            ModifierProducerRelease::Released {
                producers_remain: false,
                ..
            }
        ));
        assert_eq!(
            latch.on_physical_release(None, Instant::now()),
            PhysicalRelease::Released
        );
    }

    #[test]
    fn disabled_hold_threshold_has_no_press_deadline() {
        let pressed_at = Instant::now();
        let mut latch = modifier_entry(
            ModifierCombination::LCTRL,
            direct(0),
            policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE),
            pressed_at,
        );

        assert_eq!(latch.phase, StickyPhase::PressDeadlineInactive);
        assert_eq!(latch.deadline(), None);
        assert_eq!(latch.timing_marker.instant(), Some(pressed_at));
        assert_eq!(
            latch.on_physical_release(None, pressed_at + Duration::from_secs(2)),
            PhysicalRelease::Latched
        );
        assert_eq!(latch.phase, StickyPhase::Latched);
        assert!(latch.timing_marker.instant().is_some());
    }

    #[test]
    fn configured_hold_threshold_releases_after_deferred_timeout() {
        let mut hold_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        hold_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_millis(300));
        let mut latch = modifier_entry(ModifierCombination::LCTRL, direct(0), hold_policy, Instant::now());
        let deadline = latch.timing_marker.instant().unwrap();

        assert_eq!(latch.deadline_disposition(deadline), DeadlineDisposition::Deferred);
        assert_eq!(latch.phase, StickyPhase::HoldQualified);
        assert_eq!(latch.on_physical_release(None, deadline), PhysicalRelease::Released);
        assert_eq!(latch.timing_marker.instant(), None);
    }

    #[test]
    fn configured_hold_threshold_is_inclusive() {
        let mut hold_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        hold_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_millis(300));
        let mut short_press = modifier_entry(ModifierCombination::LCTRL, direct(0), hold_policy, Instant::now());
        let threshold = short_press.timing_marker.instant().unwrap();
        let just_before_threshold = threshold - Duration::from_millis(1);

        assert_eq!(
            short_press.on_physical_release(None, just_before_threshold),
            PhysicalRelease::Latched
        );
        assert_eq!(short_press.phase, StickyPhase::Latched);
        assert_eq!(
            short_press.timing_marker.instant(),
            Some(just_before_threshold + hold_policy.timeout)
        );

        let mut threshold_press = modifier_entry(ModifierCombination::LCTRL, direct(0), hold_policy, Instant::now());
        let threshold = threshold_press.timing_marker.instant().unwrap();

        assert_eq!(
            threshold_press.on_physical_release(None, threshold),
            PhysicalRelease::Released
        );
        assert_eq!(threshold_press.timing_marker.instant(), None);
    }

    #[test]
    fn hold_threshold_may_exceed_the_latched_timeout() {
        let mut hold_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        hold_policy.timeout = Duration::from_millis(300);
        hold_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_secs(1));
        let pressed_at = Instant::now();
        let released_at = pressed_at + Duration::from_millis(600);
        let mut latch = modifier_entry(ModifierCombination::LCTRL, direct(0), hold_policy, pressed_at);

        assert_eq!(latch.on_physical_release(None, released_at), PhysicalRelease::Latched);
        assert_eq!(latch.phase, StickyPhase::Latched);
        assert_eq!(
            latch.timing_marker.instant(),
            Some(released_at + hold_policy.timeout)
        );
    }

    #[test]
    fn hold_threshold_uses_original_buffered_press_time() {
        let mut hold_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        hold_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_millis(300));
        let pressed_at = Instant::now();
        let dispatched_at = pressed_at + Duration::from_millis(250);
        let mut latch = modifier_entry(ModifierCombination::LCTRL, direct(0), hold_policy, pressed_at);

        assert_eq!(
            latch.on_physical_release(None, dispatched_at + Duration::from_millis(50)),
            PhysicalRelease::Released
        );
    }

    #[test]
    fn overlapping_modifier_preserves_chord_hold_start() {
        let mut hold_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        hold_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_millis(300));
        let first_press = Instant::now();
        let second_press = first_press + Duration::from_millis(250);
        let release_time = first_press + Duration::from_millis(400);
        let mut latch = modifier_entry(ModifierCombination::LCTRL, direct(0), hold_policy, first_press);
        let mut latch_effect = StickyModifierEffect::new(latch.modifiers(), latch.source);
        latch.add_modifier_producer(&mut latch_effect, ModifierCombination::LSHIFT, direct(1));
        latch.begin_modifier_press(direct(1), hold_policy, second_press);

        assert!(matches!(
            latch.on_exact_modifier_release(&mut latch_effect, ModifierCombination::LSHIFT, direct(1)),
            ModifierProducerRelease::Released {
                producers_remain: true,
                ..
            }
        ));
        assert!(matches!(
            latch.on_exact_modifier_release(&mut latch_effect, ModifierCombination::LCTRL, direct(0)),
            ModifierProducerRelease::Released {
                producers_remain: false,
                ..
            }
        ));
        assert_eq!(latch.on_physical_release(None, release_time), PhysicalRelease::Released);

        let mut reverse_release = modifier_entry(ModifierCombination::LCTRL, direct(0), hold_policy, first_press);
        let mut reverse_release_effect = StickyModifierEffect::new(reverse_release.modifiers(), reverse_release.source);
        reverse_release.add_modifier_producer(&mut reverse_release_effect, ModifierCombination::LSHIFT, direct(1));
        reverse_release.begin_modifier_press(direct(1), hold_policy, second_press);
        assert!(matches!(
            reverse_release.on_exact_modifier_release(
                &mut reverse_release_effect,
                ModifierCombination::LCTRL,
                direct(0)
            ),
            ModifierProducerRelease::Released {
                producers_remain: true,
                ..
            }
        ));
        assert!(matches!(
            reverse_release.on_exact_modifier_release(
                &mut reverse_release_effect,
                ModifierCombination::LSHIFT,
                direct(1)
            ),
            ModifierProducerRelease::Released {
                producers_remain: false,
                ..
            }
        ));
        assert_eq!(
            reverse_release.on_physical_release(None, release_time),
            PhysicalRelease::Released
        );
    }

    #[test]
    fn latest_modifier_policy_uses_chord_hold_start() {
        let mut first_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        first_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_millis(300));
        let mut latest_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        latest_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_millis(500));
        let first_press = Instant::now();
        let mut latch = modifier_entry(ModifierCombination::LCTRL, direct(0), first_policy, first_press);
        let mut latch_effect = StickyModifierEffect::new(latch.modifiers(), latch.source);
        latch.add_modifier_producer(&mut latch_effect, ModifierCombination::LSHIFT, direct(1));
        latch.begin_modifier_press(direct(1), latest_policy, first_press + Duration::from_millis(250));

        assert_eq!(
            latch.on_physical_release(None, first_press + Duration::from_millis(400)),
            PhysicalRelease::Latched
        );

        let mut timeout_first = modifier_entry(ModifierCombination::LCTRL, direct(0), first_policy, first_press);
        let mut timeout_first_effect = StickyModifierEffect::new(timeout_first.modifiers(), timeout_first.source);
        assert_eq!(
            timeout_first.deadline_disposition(first_press + Duration::from_millis(300)),
            DeadlineDisposition::Deferred
        );
        timeout_first.add_modifier_producer(&mut timeout_first_effect, ModifierCombination::LSHIFT, direct(1));
        timeout_first.begin_modifier_press(direct(1), latest_policy, first_press + Duration::from_millis(400));
        assert_eq!(
            timeout_first.on_physical_release(None, first_press + Duration::from_millis(450)),
            PhysicalRelease::Latched
        );
    }

    #[test]
    fn mixed_modifier_profiles_are_independent_of_deadline_poll_order() {
        let mut enabled_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        enabled_policy.release_after_hold = StickyKeyHoldDuration::from_duration(Duration::from_millis(500));
        let mut disabled_policy = policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE);
        disabled_policy.timeout = Duration::from_millis(300);
        let first_press = Instant::now();

        for poll_first in [false, true] {
            let mut disabled_then_enabled =
                modifier_entry(ModifierCombination::LCTRL, direct(0), disabled_policy, first_press);
            let mut disabled_then_enabled_effect =
                StickyModifierEffect::new(disabled_then_enabled.modifiers(), disabled_then_enabled.source);
            if poll_first {
                assert_eq!(
                    disabled_then_enabled.deadline_disposition(first_press + Duration::from_millis(300)),
                    DeadlineDisposition::Pending
                );
            }
            disabled_then_enabled.add_modifier_producer(
                &mut disabled_then_enabled_effect,
                ModifierCombination::LSHIFT,
                direct(1),
            );
            disabled_then_enabled.begin_modifier_press(
                direct(1),
                enabled_policy,
                first_press + Duration::from_millis(400),
            );
            assert_eq!(
                disabled_then_enabled.on_physical_release(None, first_press + Duration::from_millis(450)),
                PhysicalRelease::Latched
            );

            let mut enabled_then_disabled =
                modifier_entry(ModifierCombination::LCTRL, direct(0), enabled_policy, first_press);
            let mut enabled_then_disabled_effect =
                StickyModifierEffect::new(enabled_then_disabled.modifiers(), enabled_then_disabled.source);
            if poll_first {
                assert_eq!(
                    enabled_then_disabled.deadline_disposition(first_press + Duration::from_millis(500)),
                    DeadlineDisposition::Deferred
                );
            }
            enabled_then_disabled.add_modifier_producer(
                &mut enabled_then_disabled_effect,
                ModifierCombination::LSHIFT,
                direct(1),
            );
            enabled_then_disabled.begin_modifier_press(
                direct(1),
                disabled_policy,
                first_press + Duration::from_millis(600),
            );
            assert_eq!(
                enabled_then_disabled.on_physical_release(None, first_press + Duration::from_millis(650)),
                PhysicalRelease::Latched
            );
        }
    }

    #[test]
    fn buffered_foreign_press_claims_latch_until_action_resolves() {
        let mut latch = modifier_entry(
            ModifierCombination::LCTRL,
            direct(0),
            policy(StickyKeyReleaseMode::OTHER_KEY_PRESS),
            Instant::now(),
        );
        assert_eq!(
            latch.on_physical_release(None, Instant::now()),
            PhysicalRelease::Latched
        );

        latch.claim_buffered_press(direct(1));
        assert!(latch.buffered_claim);
        assert_eq!(latch.timing_marker.instant(), None);

        latch.finish_buffered_claim();
        assert!(!latch.buffered_claim);
        assert!(latch.timing_marker.instant().is_some());
    }

    #[test]
    fn active_state_stores_actions_in_one_uniform_collection() {
        let mut state = StickyKeyState::default();
        let modifier = modifier_entry(
            ModifierCombination::LCTRL,
            direct(0),
            policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE),
            Instant::now(),
        );
        let layer = StickyEntry::new(
            Action::LayerOn(2),
            direct(1),
            policy(StickyKeyReleaseMode::LAYER_EXIT),
            Instant::now(),
        );

        state.insert(modifier).unwrap();
        state.insert(layer).unwrap();

        assert!(
            state
                .active
                .iter()
                .flatten()
                .any(|entry| { entry.action == Action::Modifier(ModifierCombination::LCTRL) })
        );
        assert!(
            state
                .active
                .iter()
                .flatten()
                .any(|entry| entry.action == Action::LayerOn(2))
        );

        let overflow = StickyEntry::new(
            Action::KeyWithModifier(HidKeyCode::A, ModifierCombination::LSHIFT),
            direct(2),
            policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE),
            Instant::now(),
        );
        assert_eq!(state.insert(overflow).unwrap_err().action, overflow.action);
    }

    #[test]
    fn removing_modifier_entry_clears_its_producer_effect() {
        let mut state = StickyKeyState::default();
        let index = state
            .insert(modifier_entry(
                ModifierCombination::LCTRL,
                direct(0),
                policy(StickyKeyReleaseMode::OTHER_KEY_RELEASE),
                Instant::now(),
            ))
            .unwrap();
        assert_eq!(state.modifier_effect.effective(), ModifierCombination::LCTRL);

        state.take(index).unwrap();

        assert_eq!(state.modifier_index(), None);
        assert_eq!(state.modifier_effect.effective(), ModifierCombination::new());
        assert!(state.modifier_effect.producers.iter().all(Option::is_none));
    }

    #[test]
    fn stale_direct_and_combo_releases_cannot_remove_a_current_same_mask_producer() {
        let modifiers = ModifierCombination::LSHIFT;
        let mut direct_effect = StickyModifierEffect::new(modifiers, direct(1));

        assert_eq!(
            release_producer(&mut direct_effect, modifiers, KeyboardEventSource::Combo(0)),
            ModifierProducerRelease::Unmatched
        );
        assert_eq!(direct_effect.effective(), modifiers);

        let mut combo_effect = StickyModifierEffect::new(modifiers, KeyboardEventSource::Combo(1));
        assert_eq!(
            release_producer(&mut combo_effect, modifiers, direct(0)),
            ModifierProducerRelease::Unmatched
        );
        assert_eq!(
            release_producer(&mut combo_effect, modifiers, KeyboardEventSource::Combo(0)),
            ModifierProducerRelease::Unmatched
        );
        assert_eq!(combo_effect.effective(), modifiers);
    }

    #[test]
    fn same_mask_combo_siblings_release_only_their_own_slot() {
        let modifiers = ModifierCombination::LSHIFT;
        let mut effect = StickyModifierEffect::new(modifiers, KeyboardEventSource::Combo(0));
        assert_eq!(
            effect.begin_press(modifiers, KeyboardEventSource::Combo(3)),
            ModifierProducerInsert::Added
        );

        assert!(matches!(
            release_producer(&mut effect, modifiers, KeyboardEventSource::Combo(0)),
            ModifierProducerRelease::Released {
                removed: ModifierProducer {
                    source: KeyboardEventSource::Combo(0),
                    modifiers: removed_modifiers,
                },
                producers_remain: true,
                ..
            } if removed_modifiers == modifiers
        ));
        assert!(matches!(
            release_producer(&mut effect, modifiers, KeyboardEventSource::Combo(3)),
            ModifierProducerRelease::Released {
                removed: ModifierProducer {
                    source: KeyboardEventSource::Combo(3),
                    modifiers: removed_modifiers,
                },
                producers_remain: false,
                ..
            } if removed_modifiers == modifiers
        ));
    }

    #[test]
    fn eight_combo_slots_report_the_exact_removed_owner() {
        let modifiers = ModifierCombination::LCTRL;
        let mut effect = StickyModifierEffect::new(modifiers, KeyboardEventSource::Combo(0));
        for index in 1..MAX_STICKY_MODIFIER_PRODUCERS {
            assert_eq!(
                effect.begin_press(modifiers, KeyboardEventSource::Combo(index as u8)),
                ModifierProducerInsert::Added
            );
        }

        for index in [4, 0, 7, 2, 5, 1, 6, 3] {
            assert!(matches!(
                release_producer(&mut effect, modifiers, KeyboardEventSource::Combo(index)),
                ModifierProducerRelease::Released {
                    removed: ModifierProducer {
                        source: KeyboardEventSource::Combo(removed_index),
                        modifiers: removed_modifiers,
                    },
                    ..
                } if removed_index == index && removed_modifiers == modifiers
            ));
        }
    }

    #[test]
    fn modifier_producer_insertion_is_atomic_at_capacity() {
        let mut effect = StickyModifierEffect::new(ModifierCombination::LCTRL, direct(0));
        for index in 1..MAX_STICKY_MODIFIER_PRODUCERS {
            assert_eq!(
                effect.begin_press(ModifierCombination::LSHIFT, direct(index as u8)),
                ModifierProducerInsert::Added
            );
        }
        let producers = effect.producers;
        let effective = effect.effective();

        assert_eq!(
            effect.begin_press(ModifierCombination::LALT, direct(9)),
            ModifierProducerInsert::Full
        );
        assert_eq!(effect.producers, producers);
        assert_eq!(effect.effective(), effective);
    }

    #[test]
    fn rejected_releases_beyond_both_old_capacities_preserve_accepted_owners() {
        let modifiers = ModifierCombination::LCTRL;
        for combo_sources in [false, true] {
            let source = |index: usize| {
                if combo_sources {
                    KeyboardEventSource::Combo(index as u8)
                } else {
                    direct(index as u8)
                }
            };
            let mut effect = StickyModifierEffect::new(modifiers, source(0));
            for index in 1..MAX_STICKY_MODIFIER_PRODUCERS {
                assert_eq!(
                    effect.begin_press(modifiers, source(index)),
                    ModifierProducerInsert::Added
                );
            }
            for index in MAX_STICKY_MODIFIER_PRODUCERS..(MAX_STICKY_MODIFIER_PRODUCERS * 3) {
                assert_eq!(
                    effect.begin_press(modifiers, source(index)),
                    ModifierProducerInsert::Full
                );
            }

            for index in (MAX_STICKY_MODIFIER_PRODUCERS..(MAX_STICKY_MODIFIER_PRODUCERS * 3)).rev() {
                assert_eq!(
                    release_producer(&mut effect, modifiers, source(index)),
                    ModifierProducerRelease::Unmatched
                );
            }
            assert_eq!(effect.effective(), modifiers);
            assert_eq!(effect.producers.iter().flatten().count(), MAX_STICKY_MODIFIER_PRODUCERS);
        }
    }

    #[test]
    fn direct_and_combo_identity_use_the_same_release_transition() {
        let modifiers = ModifierCombination::LCTRL;
        let mut direct_effect = StickyModifierEffect::new(modifiers, direct(0));
        let mut combo_effect = StickyModifierEffect::new(modifiers, KeyboardEventSource::Combo(3));

        for release in [
            release_producer(&mut direct_effect, modifiers, direct(0)),
            release_producer(&mut combo_effect, modifiers, KeyboardEventSource::Combo(3)),
        ] {
            assert!(matches!(
                release,
                ModifierProducerRelease::Released {
                    old_effective,
                    new_effective,
                    producers_remain: false,
                    ..
                } if old_effective == modifiers && new_effective == ModifierCombination::new()
            ));
        }
    }

    #[test]
    fn overlapping_modifier_producers_keep_shared_bits() {
        let mut effect = StickyModifierEffect::new(ModifierCombination::LCTRL, direct(0));
        effect.begin_press(ModifierCombination::LCTRL | ModifierCombination::LSHIFT, direct(1));

        assert!(matches!(
            release_producer(&mut effect, ModifierCombination::LCTRL, direct(0)),
            ModifierProducerRelease::Released {
                old_effective,
                new_effective,
                producers_remain: true,
                ..
            } if old_effective == ModifierCombination::LCTRL | ModifierCombination::LSHIFT
                && new_effective == ModifierCombination::LCTRL | ModifierCombination::LSHIFT
        ));
    }

    #[test]
    fn retained_modifiers_combine_with_live_producers() {
        let mut effect = StickyModifierEffect::new(ModifierCombination::LSHIFT, direct(1));
        effect.retain(ModifierCombination::LCTRL);

        assert_eq!(
            effect.effective(),
            ModifierCombination::LCTRL | ModifierCombination::LSHIFT
        );
        assert!(matches!(
            release_producer(&mut effect, ModifierCombination::LSHIFT, direct(1)),
            ModifierProducerRelease::Released {
                old_effective,
                new_effective,
                producers_remain: false,
                ..
            } if old_effective == ModifierCombination::LCTRL | ModifierCombination::LSHIFT
                && new_effective == ModifierCombination::LCTRL
        ));
    }

    #[test]
    fn sticky_entry_runtime_storage_is_compact() {
        use core::mem::size_of;

        type OptionBasedEntry = (
            Action,
            KeyboardEventSource,
            StickyKeyPolicy,
            StickyPhase,
            u16,
            Option<Instant>,
            bool,
        );

        assert_eq!(size_of::<OptionalInstant>(), size_of::<Instant>());
        assert_eq!(size_of::<Option<StickyEntry>>(), size_of::<StickyEntry>());
        assert!(size_of::<StickyEntry>() < size_of::<OptionBasedEntry>());
    }

    #[test]
    fn deadline_from_saturates_to_none_on_tick_overflow() {
        let start = Instant::from_ticks(10);
        assert_eq!(deadline_from(start, Duration::MAX), OptionalInstant::NONE);
        assert_eq!(
            deadline_from(start, Duration::from_ticks(u64::MAX - 5)),
            OptionalInstant::NONE
        );
        assert_eq!(
            deadline_from(start, Duration::from_ticks(u64::MAX - 10)),
            OptionalInstant::NONE
        );
        assert_eq!(
            deadline_from(start, Duration::from_ticks(5)).instant(),
            Some(Instant::from_ticks(15))
        );
    }
}
