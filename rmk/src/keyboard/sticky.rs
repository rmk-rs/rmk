//! Sticky key lifetimes and their keyboard actions.

use embassy_time::{Duration, Instant};
use rmk_types::action::Action;
use rmk_types::keycode::KeyCode;
use rmk_types::modifier::ModifierCombination;
use rmk_types::sticky::StickyOnKeyReleaseMode;

use crate::MAX_ACTIVE_STICKIES;
use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::keyboard::Keyboard;

pub(super) enum StickyEdge {
    Done,
    Release,
    Arm,
}

/// How `release_stickies` detects output changes and builds the resulting keyboard HID report.
#[derive(Clone, Copy)]
pub(super) enum StickyReleaseReport {
    /// Compare and send resolved modifiers (`pressed` controls Caps Word shift).
    Resolved(bool),
    /// Compare resolved modifiers and keycodes, but send an unmodified report (`MacroOp::Char` pre-press).
    ClearModifiers,
    /// Wire already carries `mods`; send `mods` only if held keycodes change (`MacroOp::Char` post-press/release).
    FixedModifiers(ModifierCombination),
}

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
        matches!(self, Self::Waiting | Self::WaitingForever | Self::Consuming(_))
    }
}

/// One held sticky output; its slot index supplies its stable `Sticky(slot)` identity.
struct StickyEntry {
    /// Hold start time in `Held`; expiry deadline in `Waiting`.
    time: Instant,
    trigger: Action,
    target: Action,
    origin: KeyboardEventSource,
    phase: Phase,
    profile: u8,
    /// Active layer when this sticky key was armed, for `layer_change` release.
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
}

/// Active sticky keys.
pub(super) struct StickyState {
    slots: [Option<StickyEntry>; MAX_ACTIVE_STICKIES],
}

impl Default for StickyState {
    fn default() -> Self {
        Self {
            slots: [const { None }; MAX_ACTIVE_STICKIES],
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

    /// Whether pressing `Sticky(action, profile)` from `origin` matches an already-held or cancellable sticky.
    pub(super) fn matches_sticky_press(&self, origin: KeyboardEventSource, action: Action, profile: u8) -> bool {
        self.slots.iter().flatten().any(|s| {
            (s.origin == origin && s.phase.is_held())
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

    /// Mark stickies waiting on `source` to release as ready to release.
    /// Returns `true` if any sticky transitioned to `Phase::Releasing`.
    pub(super) fn release_consumers(&mut self, source: KeyboardEventSource) -> bool {
        let mut released = false;
        for sticky in self.slots.iter_mut().flatten() {
            if matches!(sticky.phase, Phase::Consuming(src) if src == source) {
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
        origin: KeyboardEventSource,
        profile: u8,
    ) {
        self.stickies.slots[slot as usize] = Some(StickyEntry {
            time: self.input_time,
            trigger,
            target,
            origin,
            phase: Phase::Held,
            profile,
            layer: self.keymap.active_layer(),
        });
    }

    /// Earliest waiting expiry not blocked by a pending combo, undecided morse key, or paused queue.
    pub(super) fn next_sticky_deadline(&self) -> Option<Instant> {
        self.stickies
            .slots
            .iter()
            .flatten()
            .filter_map(|e| {
                (matches!(e.phase, Phase::Waiting) && !self.held_buffer.blocks_deadline(e.time)).then_some(e.time)
            })
            .min()
    }

    /// Advance sticky state for a source press/release edge and report the follow-up step.
    pub(super) fn sticky_edge(&mut self, action: Action, profile: u8, event: KeyboardEvent, at: Instant) -> StickyEdge {
        for sticky in self.stickies.slots.iter_mut().flatten() {
            if sticky.origin == event.source && sticky.phase.is_held() {
                if event.pressed {
                    return StickyEdge::Done;
                }
                if matches!(sticky.phase, Phase::Held) {
                    let cfg = self.keymap.sticky_profile(sticky.profile);
                    if cfg.hold_timeout_ms == 0
                        || at.saturating_duration_since(sticky.time) < Duration::from_millis(cfg.hold_timeout_ms as u64)
                    {
                        sticky.enter_waiting(at, cfg.wait_timeout_ms);
                        return StickyEdge::Done;
                    }
                }
                sticky.phase = Phase::Releasing;
                return StickyEdge::Release;
            }
        }
        if !event.pressed {
            return StickyEdge::Done;
        }
        let mut cancel = false;
        for sticky in self.stickies.slots.iter_mut().flatten() {
            if sticky.trigger == action && sticky.profile == profile && sticky.phase.is_cancellable() {
                sticky.phase = Phase::Releasing;
                cancel = true;
            }
        }
        if cancel { StickyEdge::Release } else { StickyEdge::Arm }
    }

    /// Mark waiting stickies expired by `now` (and not blocked) or invalidated by an external
    /// layer change for release; returns whether `release_stickies` needs to run.
    pub(super) fn mark_expired_stickies(&mut self, now: Instant) -> bool {
        if self.stickies.is_empty() {
            return false;
        }
        let active_layer = self.keymap.active_layer();
        let mut release = false;
        for sticky in self.stickies.slots.iter_mut().flatten() {
            if (matches!(sticky.phase, Phase::Waiting)
                && sticky.time <= now
                && !self.held_buffer.blocks_deadline(sticky.time))
                || (sticky.phase.is_cancellable()
                    && sticky.layer != active_layer
                    && self.keymap.sticky_profile(sticky.profile).release_on.layer_change())
            {
                sticky.phase = Phase::Releasing;
                release = true;
            }
        }
        release
    }

    /// Expire waiting stickies whose deadlines have passed by `now` and are not blocked.
    pub(super) fn expire_stickies(&mut self, now: Instant) -> impl Future<Output = ()> {
        let expired = self.mark_expired_stickies(now);
        if expired {
            self.input_time = now;
        }
        async move {
            if expired {
                self.release_stickies(StickyReleaseReport::Resolved(false)).await;
            }
        }
    }

    /// Apply pre-press (`holder: None`) or post-press (`Some(holder)`) sticky transitions.
    /// Returns `true` if any sticky transitioned to `Phase::Releasing`.
    pub(super) fn on_sticky_press(
        &mut self,
        action: Action,
        origin: KeyboardEventSource,
        holder: Option<KeyboardEventSource>,
    ) -> bool {
        if self.stickies.is_empty() || !is_consumable_action(action) {
            return false;
        }
        let mut released = false;
        for sticky in self.stickies.slots.iter_mut().flatten() {
            let waiting = sticky.phase.is_waiting();
            if !waiting && (holder.is_none() || !matches!(sticky.phase, Phase::Held)) {
                continue;
            }
            let p = self.keymap.sticky_profile(sticky.profile);
            let mode = p.release_on.key();
            if holder.is_none() && mode != StickyOnKeyReleaseMode::BeforePress {
                continue;
            }
            let ignored = p.ignore.is_some_and(|ignore| {
                let (pos, hand) = self.keymap.source_pos_and_hand(origin);
                ignore.matches(Some(action), pos, hand)
            });
            match (holder, waiting, ignored, mode) {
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

    fn sticky_report_mods(&self, report: StickyReleaseReport) -> (ModifierCombination, ModifierCombination) {
        match report {
            StickyReleaseReport::Resolved(pressed) => {
                let mods = self.resolve_modifiers(pressed);
                (mods, mods)
            }
            StickyReleaseReport::ClearModifiers => (self.resolve_modifiers(false), ModifierCombination::new()),
            StickyReleaseReport::FixedModifiers(mods) => (mods, mods),
        }
    }

    /// Drain all pending sticky releases and layer/consumer cascades in slot order.
    pub(super) async fn release_stickies(&mut self, report: StickyReleaseReport) {
        if self.stickies.is_empty() {
            return;
        }
        let mut before = None;
        let mut keyboard_report = false;
        loop {
            let active_layer = self.keymap.active_layer();
            let slot = self.stickies.slots.iter().enumerate().position(|(i, entry)| {
                entry.as_ref().is_some_and(|s| {
                    matches!(s.phase, Phase::Releasing)
                        || (matches!(
                            s.target,
                            Action::LayerOn(_)
                                | Action::LayerOnWithModifier(_, _)
                                | Action::TriLayerLower
                                | Action::TriLayerUpper
                        ) && !self.keymap.holds_layer(KeyboardEventSource::Sticky(i as u8)))
                        || (s.phase.is_cancellable()
                            && s.layer != active_layer
                            && self.keymap.sticky_profile(s.profile).release_on.layer_change())
                })
            });
            let Some(slot) = slot else { break };
            before.get_or_insert_with(|| (self.sticky_report_mods(report).0, self.report_keycodes()));
            let StickyEntry { target, origin, .. } = self.stickies.slots[slot].take().unwrap();
            let source = KeyboardEventSource::Sticky(slot as u8);
            // Mark consumers before awaiting so neither `StickyEntry` nor `source` stays live across `.await`.
            self.stickies.release_consumers(source);
            let release = KeyboardEvent { source, pressed: false };
            keyboard_report |= self.execute_action(target, release, origin).await;
        }
        if keyboard_report {
            let (after_mods, send_mods) = self.sticky_report_mods(report);
            if before != Some((after_mods, self.report_keycodes())) {
                self.send_keyboard_report(send_mods).await;
            }
        }
    }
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
