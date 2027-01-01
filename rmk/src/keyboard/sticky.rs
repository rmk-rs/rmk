//! Sticky key lifetimes and their keyboard actions.

use embassy_time::{Duration, Instant};
use heapless::Vec;
use rmk_types::action::Action;
use rmk_types::keycode::{HidKeyCode, KeyCode};
use rmk_types::modifier::ModifierCombination;
use rmk_types::sticky::StickyOnKeyReleaseMode;

use crate::MAX_ACTIVE_STICKIES;
use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::keyboard::Keyboard;
use crate::keymap::KeyMap;

enum Phase {
    Held,
    HeldConsumed,
    Waiting,
    WaitingForever,
    Consuming(KeyboardEventSource),
    Releasing,
}

impl Phase {
    fn is_held(&self) -> bool {
        matches!(self, Self::Held | Self::HeldConsumed)
    }

    fn is_waiting(&self) -> bool {
        matches!(self, Self::Waiting | Self::WaitingForever)
    }

    fn is_cancellable(&self) -> bool {
        self.is_waiting() || matches!(self, Self::Consuming(_))
    }
}

/// One held sticky output; its slot index supplies its stable `Sticky(slot)` identity.
struct StickyEntry {
    /// Hold start time in `Held`; expiry deadline in `Waiting`.
    time: Instant,
    trigger: Action,
    target: Action,
    source: KeyboardEventSource,
    phase: Phase,
    profile: u8,
    /// Layer the key is bound on, for `layer_exit` release.
    layer: u8,
}

impl StickyEntry {
    fn enter_waiting(&mut self, at: Instant, wait_timeout_ms: u16) {
        if wait_timeout_ms == 0 {
            self.phase = Phase::WaitingForever;
        } else {
            let deadline = at + Duration::from_millis(wait_timeout_ms as u64);
            self.time = if matches!(self.phase, Phase::Waiting) {
                self.time.max(deadline)
            } else {
                deadline
            };
            self.phase = Phase::Waiting;
        }
    }

    fn is_layer_exited(&self, keymap: &KeyMap) -> bool {
        self.phase.is_cancellable()
            && keymap.sticky_profile(self.profile).release_on.layer_exit
            && !keymap.is_layer_on(self.layer)
    }
}

/// Active sticky keys.
pub(super) struct StickyState {
    slots: [Option<StickyEntry>; MAX_ACTIVE_STICKIES],
    /// Held keys that a slot's sticky ignored. They pause its timeout.
    ignored_held: Vec<(u8, KeyboardEventSource), 8>,
    /// Layers that were on at the last check, to notice one turning on.
    seen_layers: u128,
}

impl Default for StickyState {
    fn default() -> Self {
        Self {
            slots: [const { None }; MAX_ACTIVE_STICKIES],
            ignored_held: Vec::new(),
            seen_layers: 0,
        }
    }
}

impl StickyState {
    pub(super) fn is_empty(&self) -> bool {
        self.slots.iter().all(Option::is_none)
    }

    pub(super) fn free_slot(&self) -> Option<u8> {
        self.slots.iter().position(Option::is_none).map(|i| i as u8)
    }

    /// Whether pressing `Sticky(action, profile)` from `source` matches an already-held or cancellable sticky.
    pub(super) fn matches_sticky_press(&self, source: KeyboardEventSource, action: Action, profile: u8) -> bool {
        self.slots.iter().flatten().any(|s| {
            (s.source == source && s.phase.is_held())
                || (s.trigger == action && s.profile == profile && s.phase.is_cancellable())
        })
    }

    /// Whether any active sticky is waiting on `source` to release.
    pub(super) fn is_consuming(&self, source: KeyboardEventSource) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|s| matches!(s.phase, Phase::Consuming(src) if src == source))
    }

    /// Mark stickies used by `source`, or by any key if `None`, as ready to release.
    /// Returns `true` if any sticky transitioned to `Phase::Releasing`.
    pub(super) fn release_consumers(&mut self, source: Option<KeyboardEventSource>) -> bool {
        let mut released = false;
        for sticky in self.slots.iter_mut().flatten() {
            // A sticky chained to another one ends with it, not with the next key.
            if let Phase::Consuming(src) = sticky.phase
                && source.map_or(!matches!(src, KeyboardEventSource::Sticky(_)), |s| s == src)
            {
                sticky.phase = Phase::Releasing;
                released = true;
            }
        }
        released
    }
}

impl Keyboard<'_> {
    pub(super) fn arm_sticky(
        &mut self,
        slot: u8,
        trigger: Action,
        target: Action,
        source: KeyboardEventSource,
        profile: u8,
    ) {
        // A one-shot layer that this press used up is already off.
        let bound_layer = self.keymap.pressed_layer(source);
        let layer = if self.keymap.is_layer_on(bound_layer) {
            bound_layer
        } else {
            self.keymap.active_layer()
        };
        let mut entry = StickyEntry {
            time: self.input_time,
            trigger,
            target,
            source,
            phase: Phase::Held,
            profile,
            layer,
        };
        // Its key follows the physical key, so only the modifiers wait.
        if repeated_key(self.keymap, trigger, profile).is_some() {
            entry.enter_waiting(self.input_time, self.keymap.sticky_profile(profile).wait_timeout_ms);
        }
        // Before storing the entry, so a layer it turned on ends the others but not itself.
        self.release_on_layer_enter();
        self.stickies.slots[slot as usize] = Some(entry);
    }

    /// The key to press or release on its own because a repeating sticky holds its modifiers.
    pub(super) fn repeated_tap(&mut self, action: Action, profile: u8, event: KeyboardEvent) -> Option<HidKeyCode> {
        let Action::KeyWithModifier(key, _) = action else {
            return None;
        };
        let repeats = repeated_key(self.keymap, action, profile).is_some();
        let mut stickies = self.stickies.slots.iter_mut().flatten();
        let alone = if event.pressed {
            let sticky =
                stickies.find(|s| s.trigger == action && s.profile == profile && s.phase.is_cancellable() && repeats);
            sticky.map(|s| s.source = event.source).is_some()
        } else {
            // Release what the press sent, even if a host changed `repeat` in between.
            !stickies.any(|s| s.source == event.source && s.phase.is_held())
                && (repeats || self.registered.iter().any(|k| k.source == event.source))
        };
        alone.then_some(key)
    }

    /// Earliest waiting expiry not blocked by a pending combo, undecided morse key, or paused queue.
    pub(super) fn next_sticky_deadline(&self) -> Option<Instant> {
        self.stickies
            .slots
            .iter()
            .enumerate()
            .filter_map(|(slot, e)| {
                let e = e.as_ref()?;
                (matches!(e.phase, Phase::Waiting)
                    && !self.stickies.ignored_held.iter().any(|&(s, _)| s as usize == slot)
                    && !self.held_buffer.blocks_deadline(e.time))
                .then_some(e.time)
            })
            .min()
    }

    /// Advance sticky state for a source press/release edge.
    /// Returns `true` when the press should arm a new sticky entry; otherwise marks any
    /// ended or cancelled entries as `Phase::Releasing`.
    pub(super) fn sticky_edge(&mut self, action: Action, profile: u8, event: KeyboardEvent, at: Instant) -> bool {
        for sticky in self.stickies.slots.iter_mut().flatten() {
            if sticky.source == event.source && sticky.phase.is_held() {
                if event.pressed {
                    return false;
                }
                if matches!(sticky.phase, Phase::Held) {
                    let cfg = self.keymap.sticky_profile(sticky.profile);
                    if cfg.hold_timeout_ms == 0
                        || at.saturating_duration_since(sticky.time) < Duration::from_millis(cfg.hold_timeout_ms as u64)
                    {
                        sticky.enter_waiting(at, cfg.wait_timeout_ms);
                        return false;
                    }
                }
                sticky.phase = Phase::Releasing;
                return false;
            }
        }
        if !event.pressed {
            return false;
        }
        let mut cancel = false;
        for sticky in self.stickies.slots.iter_mut().flatten() {
            let same = sticky.trigger == action && sticky.profile == profile;
            // A new sticky layer replaces an unused one, which would win if it were higher.
            let replaced = matches!((sticky.target, action), (Action::LayerOn(_), Action::LayerOn(_)))
                && self.keymap.sticky_profile(sticky.profile).release_on.key != StickyOnKeyReleaseMode::None;
            if sticky.phase.is_cancellable() && (same || replaced) {
                sticky.phase = Phase::Releasing;
                cancel |= same;
            } else if replaced && matches!(sticky.phase, Phase::Held) {
                sticky.phase = Phase::HeldConsumed;
            }
        }
        !cancel
    }

    /// End `layer_enter` stickies if a layer turned on since the last check; a held one ends on release.
    fn release_on_layer_enter(&mut self) -> bool {
        let layers = self.keymap.layers_on();
        let entered = layers & !self.stickies.seen_layers != 0;
        self.stickies.seen_layers = layers;
        let mut release = false;
        for sticky in self.stickies.slots.iter_mut().flatten() {
            if !entered || !self.keymap.sticky_profile(sticky.profile).release_on.layer_enter {
                continue;
            }
            if sticky.phase.is_cancellable() {
                sticky.phase = Phase::Releasing;
                release = true;
            } else if matches!(sticky.phase, Phase::Held) {
                sticky.phase = Phase::HeldConsumed;
            }
        }
        release
    }

    /// Mark waiting stickies expired by `now` (and not blocked) or invalidated by an external
    /// layer change for release; returns whether `release_stickies` needs to run.
    pub(super) fn mark_expired_stickies(&mut self, now: Instant) -> bool {
        if self.stickies.is_empty() {
            return false;
        }
        let mut release = self.release_on_layer_enter();
        for (slot, sticky) in self.stickies.slots.iter_mut().enumerate() {
            let Some(sticky) = sticky else { continue };
            if (matches!(sticky.phase, Phase::Waiting)
                && sticky.time <= now
                && !self.stickies.ignored_held.iter().any(|&(s, _)| s as usize == slot)
                && !self.held_buffer.blocks_deadline(sticky.time))
                || sticky.is_layer_exited(self.keymap)
            {
                sticky.phase = Phase::Releasing;
                release = true;
            }
        }
        release
    }

    /// Expire waiting stickies due by `now` and, on a fresh press into an idle queue, release
    /// already-consumed stickies before combo lookup.
    pub(super) async fn expire_stickies(&mut self, now: Instant, event: Option<KeyboardEvent>) {
        let mut release = self.mark_expired_stickies(now);
        if event.is_some_and(|e| {
            e.pressed
                && !matches!(
                    e.source,
                    KeyboardEventSource::KeyCode(_) | KeyboardEventSource::TempLayer(_)
                )
        }) && !self.macro_holds_queue
            && !self.held_buffer.blocks_deadline(Instant::MAX)
        {
            release |= self.stickies.release_consumers(None);
        }
        if release {
            self.input_time = now;
            self.release_stickies(false, None).await;
        }
    }

    /// Apply pre-press (`holder: None`) or post-press (`Some(holder)`) sticky transitions.
    /// Returns `true` if any sticky transitioned to `Phase::Releasing`.
    pub(super) fn on_sticky_press(
        &mut self,
        action: Action,
        source: KeyboardEventSource,
        holder: Option<KeyboardEventSource>,
    ) -> bool {
        if self.stickies.is_empty() || !is_consumable_action(action) {
            return false;
        }
        let mut released = false;
        for (slot, sticky) in self.stickies.slots.iter_mut().enumerate() {
            let Some(sticky) = sticky else { continue };
            let waiting = sticky.phase.is_waiting();
            if !waiting && (holder.is_none() || !matches!(sticky.phase, Phase::Held)) {
                continue;
            }
            let p = self.keymap.sticky_profile(sticky.profile);
            let mode = p.release_on.key;
            if holder.is_none() && mode != StickyOnKeyReleaseMode::BeforePress {
                continue;
            }
            let is_own_tap = source == sticky.source
                && repeated_key(self.keymap, sticky.trigger, sticky.profile)
                    .is_some_and(|(key, _)| action == Action::Key(KeyCode::Hid(key)));
            let ignored = is_own_tap || self.keymap.matches_sticky_ignore(sticky.profile, action, source);
            // A macro may never release its key, so it can't pause the timeout.
            if ignored
                && let Some(holder) = holder
                && !matches!(holder, KeyboardEventSource::Macro | KeyboardEventSource::Sticky(_))
            {
                let _ = self.stickies.ignored_held.push((slot as u8, holder));
            }
            // Modifiers combine with a waiting sticky modifier instead of using it up. In `AfterRelease`
            // mode another sticky modifier is chained instead, so both end together, unless this one repeats.
            let joins = waiting
                && holds_modifier(action)
                && holds_modifier(sticky.target)
                && !(mode == StickyOnKeyReleaseMode::AfterRelease
                    && matches!(holder, Some(KeyboardEventSource::Sticky(_)))
                    && repeated_key(self.keymap, sticky.trigger, sticky.profile).is_none());
            match (holder, waiting, ignored || joins, mode) {
                (None, true, false, StickyOnKeyReleaseMode::BeforePress)
                | (Some(_), true, false, StickyOnKeyReleaseMode::AfterPress) => {
                    sticky.phase = Phase::Releasing;
                    released = true;
                }
                (Some(holder), true, false, StickyOnKeyReleaseMode::AfterRelease) => {
                    sticky.phase = Phase::Consuming(holder);
                }
                (Some(_), true, true, _) => sticky.enter_waiting(self.input_time, p.wait_timeout_ms),
                (Some(holder), false, false, _) if !matches!(holder, KeyboardEventSource::Sticky(_)) => {
                    sticky.phase = Phase::HeldConsumed;
                }
                _ => {}
            }
        }
        released
    }

    /// Mark stickies used by `source` as ready to release and restart the timeouts it paused.
    pub(super) fn on_sticky_release(&mut self, source: KeyboardEventSource) {
        self.stickies.release_consumers(Some(source));
        self.stickies.ignored_held.retain(|&(slot, held)| {
            if held == source
                && let Some(sticky) = &mut self.stickies.slots[slot as usize]
                && sticky.phase.is_waiting()
            {
                let wait_timeout_ms = self.keymap.sticky_profile(sticky.profile).wait_timeout_ms;
                sticky.enter_waiting(self.input_time, wait_timeout_ms);
            }
            held != source
        });
    }

    /// Drain all pending sticky releases and layer/consumer cascades in slot order.
    /// When `fixed_modifiers` is `Some(mods)`, sends `mods` only if held keycodes change;
    /// otherwise compares and sends `resolve_modifiers(pressed)`.
    pub(super) async fn release_stickies(&mut self, pressed: bool, fixed_modifiers: Option<ModifierCombination>) {
        if self.stickies.is_empty() {
            return;
        }
        self.release_on_layer_enter();
        let before = (
            fixed_modifiers.unwrap_or_else(|| self.resolve_modifiers(pressed)),
            self.report_keycodes(),
        );
        let mut keyboard_report = false;
        while let Some(slot) = {
            self.stickies.slots.iter().enumerate().position(|(i, entry)| {
                entry.as_ref().is_some_and(|s| {
                    matches!(s.phase, Phase::Releasing)
                        || (matches!(
                            s.target,
                            Action::LayerOn(_)
                                | Action::LayerOnWithModifier(_, _)
                                | Action::TriLayerLower
                                | Action::TriLayerUpper
                        ) && !self.keymap.holds_layer(KeyboardEventSource::Sticky(i as u8)))
                        || s.is_layer_exited(self.keymap)
                })
            })
        } {
            let StickyEntry { target, source, .. } = self.stickies.slots[slot].take().unwrap();
            self.stickies.ignored_held.retain(|&(s, _)| s as usize != slot);
            let release = KeyboardEvent {
                source: KeyboardEventSource::Sticky(slot as u8),
                pressed: false,
            };
            // Mark consumers before awaiting so `StickyEntry` doesn't stay live across `.await`.
            self.stickies.release_consumers(Some(release.source));
            keyboard_report |= self.execute_action(target, release, source).await;
        }
        if keyboard_report {
            let mods = fixed_modifiers.unwrap_or_else(|| self.resolve_modifiers(pressed));
            if before != (mods, self.report_keycodes()) {
                self.send_keyboard_report(mods).await;
            }
        }
    }
}

/// The key a repeating sticky `WM` taps on each press, and the modifiers it holds in between.
pub(super) fn repeated_key(keymap: &KeyMap, action: Action, profile: u8) -> Option<(HidKeyCode, ModifierCombination)> {
    match action {
        Action::KeyWithModifier(key, mods)
            if key != HidKeyCode::No && !key.is_modifier() && keymap.sticky_profile(profile).repeat =>
        {
            Some((key, mods))
        }
        _ => None,
    }
}

fn holds_modifier(action: Action) -> bool {
    matches!(action, Action::Modifier(_) | Action::LayerOnWithModifier(_, _))
}

/// Whether a resolved `action` can consume a sticky key (before checking `ignore`).
fn is_consumable_action(action: Action) -> bool {
    match action {
        Action::Key(KeyCode::Hid(key)) if key.is_mouse_key() => key.is_mouse_button(),
        Action::Key(_) | Action::KeyWithModifier(_, _) | Action::Modifier(_) | Action::LayerOnWithModifier(_, _) => {
            true
        }
        _ => false,
    }
}

const _: () = core::assert!(core::mem::size_of::<Option<StickyEntry>>() <= 24);
