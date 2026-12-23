//! Sticky key lifetimes and their keyboard actions.

use embassy_time::{Duration, Instant};
use rmk_types::action::{Action, KeyAction};
use rmk_types::keycode::{HidKeyCode, KeyCode};
use rmk_types::modifier::ModifierCombination;
use rmk_types::sticky::{StickyNextKeyRelease, StickyReleaseConditions};

use crate::MAX_ACTIVE_STICKIES;
use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::keyboard::Keyboard;
use crate::keyboard::held_buffer::{HeldKey, KeyState};

pub(super) enum StickyEdge {
    Done,
    Release,
    Arm,
}

#[derive(PartialEq, Eq)]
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
}

impl StickyEntry {
    fn enter_waiting(&mut self, at: Instant, wait_timeout_ms: u16) {
        if wait_timeout_ms == 0 {
            self.phase = Phase::WaitingForever;
        } else {
            let deadline = at + Duration::from_millis(wait_timeout_ms as u64);
            self.time = if self.phase == Phase::Waiting {
                self.time.max(deadline)
            } else {
                deadline
            };
            self.phase = Phase::Waiting;
        }
    }
}

/// Active sticky keys and the last observed effective layer bitmask.
pub(super) struct StickyState {
    slots: [Option<StickyEntry>; MAX_ACTIVE_STICKIES],
    layer_mask: u32,
}

impl Default for StickyState {
    fn default() -> Self {
        Self {
            slots: [const { None }; MAX_ACTIVE_STICKIES],
            layer_mask: 0,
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

    /// Whether any active sticky is waiting on `source` to release.
    pub(super) fn is_consuming(&self, source: KeyboardEventSource) -> bool {
        self.slots.iter().flatten().any(|s| s.phase == Phase::Consuming(source))
    }

    /// Mark stickies waiting on `source` to release as ready to release.
    /// Returns `true` if any sticky transitioned to `Phase::Releasing`.
    pub(super) fn release_consumers(&mut self, source: KeyboardEventSource) -> bool {
        let mut released = false;
        for sticky in self.slots.iter_mut().flatten() {
            if sticky.phase == Phase::Consuming(source) {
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
        if self.stickies.is_empty() {
            self.stickies.layer_mask = self.keymap.effective_layer_mask();
        }
        self.stickies.slots[slot as usize] = Some(StickyEntry {
            time: self.input_time,
            trigger,
            target,
            origin,
            phase: Phase::Held,
            profile,
        });
    }

    /// Earliest waiting expiry not blocked by a pending combo, undecided morse key, or paused queue.
    pub(super) fn next_sticky_deadline(&self) -> Option<Instant> {
        self.stickies
            .slots
            .iter()
            .flatten()
            .filter_map(|e| (e.phase == Phase::Waiting && !self.held_buffer.blocks_deadline(e.time)).then_some(e.time))
            .min()
    }

    /// Re-read a queued press's layer and mark any `before_next_press` stickies it consumes.
    /// Returns `true` when `release_stickies` must drain before fork evaluation.
    pub(super) fn prepare_before_press(&mut self, key: &mut HeldKey) -> bool {
        let KeyState::Queued {
            pressed: true,
            reread_layer,
        } = &mut key.state
        else {
            return false;
        };
        let source = key.source;
        let press = KeyboardEvent { source, pressed: true };
        if *reread_layer && source.is_physical() {
            key.action = self.keymap.get_action_with_layer_cache(press);
            *reread_layer = false;
        }
        if self.stickies.is_empty()
            || self
                .held_buffer
                .keys
                .iter()
                .any(|k| k.source == source && matches!(k.state, KeyState::Released(_)))
        {
            return false;
        }
        let action = match key.action {
            KeyAction::Single(a) | KeyAction::Tap(a) => a,
            KeyAction::Sticky(a, p)
                if !self.stickies.slots.iter().flatten().any(|s| {
                    (s.origin == source && s.phase.is_held())
                        || (s.trigger == a && s.profile == p && s.phase.is_cancellable())
                }) =>
            {
                a
            }
            _ => return false,
        };
        let resolved = self.resolve_action(action, press);
        if self.on_sticky_press(resolved, source, None) {
            *reread_layer = true;
            self.input_time = key.time;
            return true;
        }
        false
    }

    /// Advance sticky state for a source press/release edge and report the follow-up step.
    pub(super) fn sticky_edge(&mut self, action: Action, profile: u8, event: KeyboardEvent, at: Instant) -> StickyEdge {
        let held = self
            .stickies
            .slots
            .iter_mut()
            .flatten()
            .find(|s| s.origin == event.source && s.phase.is_held());
        if !event.pressed {
            let Some(sticky) = held else {
                return StickyEdge::Done;
            };
            if sticky.phase == Phase::Held {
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
        if held.is_some() {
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

    /// Mark waiting stickies expired by `now` (and not blocked) for release; returns whether
    /// `release_stickies` needs to drain any expiry or external layer change.
    pub(super) fn mark_expired_stickies(&mut self, now: Instant) -> bool {
        let mut expired = false;
        for sticky in self.stickies.slots.iter_mut().flatten() {
            if sticky.phase == Phase::Waiting && sticky.time <= now && !self.held_buffer.blocks_deadline(sticky.time) {
                sticky.phase = Phase::Releasing;
                expired = true;
            }
        }
        expired || (!self.stickies.is_empty() && self.keymap.effective_layer_mask() != self.stickies.layer_mask)
    }

    /// Expire waiting stickies whose deadlines have passed by `now` and are not blocked.
    pub(super) async fn expire_stickies(&mut self, now: Instant) {
        if self.mark_expired_stickies(now) {
            self.input_time = now;
            self.release_stickies(None).await;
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
        let (pos, hand) = self.keymap.source_pos_and_hand(origin);
        for sticky in self.stickies.slots.iter_mut().flatten() {
            let waiting = sticky.phase.is_waiting();
            if !waiting && (holder.is_none() || sticky.phase != Phase::Held) {
                continue;
            }
            let p = self.keymap.sticky_profile(sticky.profile);
            match holder {
                None if p.release_on.next_key() == StickyNextKeyRelease::BeforePress
                    && !p.ignore.matches(Some(action), pos, hand) =>
                {
                    sticky.phase = Phase::Releasing;
                    released = true;
                }
                Some(holder) => {
                    let ignored = p.ignore.matches(Some(action), pos, hand);
                    if !waiting {
                        if !ignored && !matches!(holder, KeyboardEventSource::Sticky(_)) {
                            sticky.phase = Phase::HeldConsumed;
                        }
                    } else if ignored {
                        sticky.enter_waiting(self.input_time, p.wait_timeout_ms);
                    } else if p.release_on.next_key() == StickyNextKeyRelease::AfterPress {
                        sticky.phase = Phase::Releasing;
                        released = true;
                    } else if p.release_on.next_key() == StickyNextKeyRelease::AfterRelease {
                        sticky.phase = Phase::Consuming(holder);
                    }
                }
                None => {}
            }
        }
        released
    }

    /// Drain all pending sticky releases and layer/consumer cascades in slot order.
    /// When `fixed_modifiers` is `Some(mods)`, send a report with `mods` only if held keycodes
    /// change (preserving text-macro modifier isolation); otherwise use resolved modifiers.
    pub(super) async fn release_stickies(&mut self, fixed_modifiers: Option<ModifierCombination>) {
        if self.stickies.is_empty() {
            return;
        }
        let mut before = None;
        let mut keyboard_report = false;
        let mut layer_events = StickyReleaseConditions::new();
        loop {
            let mask = self.keymap.effective_layer_mask();
            if (mask & !self.stickies.layer_mask) != 0 {
                layer_events.set_layer_enter(true);
            }
            if (self.stickies.layer_mask & !mask) != 0 {
                layer_events.set_layer_exit(true);
            }
            self.stickies.layer_mask = mask;
            let slot = self.stickies.slots.iter().enumerate().position(|(i, entry)| {
                entry.as_ref().is_some_and(|s| {
                    s.phase == Phase::Releasing
                        || (matches!(
                            s.target,
                            Action::LayerOn(_)
                                | Action::LayerOnWithModifier(_, _)
                                | Action::TriLayerLower
                                | Action::TriLayerUpper
                        ) && !self.keymap.holds_layer(KeyboardEventSource::Sticky(i as u8)))
                        || (layer_events.into_bits() != 0
                            && s.phase.is_cancellable()
                            && (self.keymap.sticky_profile(s.profile).release_on.into_bits()
                                & layer_events.into_bits())
                                != 0)
                })
            });
            let Some(slot) = slot else { break };
            before.get_or_insert_with(|| {
                (
                    fixed_modifiers.unwrap_or_else(|| self.resolve_modifiers(false)),
                    self.boot_keycodes(),
                )
            });
            let entry = self.stickies.slots[slot].take().unwrap();
            let source = KeyboardEventSource::Sticky(slot as u8);
            let release = KeyboardEvent { source, pressed: false };
            keyboard_report |= self.execute_action(entry.target, release, entry.origin).await;
            self.stickies.release_consumers(source);
        }
        if keyboard_report {
            let mods = fixed_modifiers.unwrap_or_else(|| self.resolve_modifiers(false));
            if before != Some((mods, self.boot_keycodes())) {
                self.send_keyboard_report(mods).await;
            }
        }
    }
}

/// Whether a resolved `action` can consume a sticky key (before checking `ignore`).
fn is_consumable_action(action: Action) -> bool {
    match action {
        Action::Key(KeyCode::Hid(key)) if key.is_mouse_key() => {
            (HidKeyCode::MouseBtn1..=HidKeyCode::MouseBtn8).contains(&key)
        }
        Action::Key(_) | Action::KeyWithModifier(_, _) | Action::Modifier(_) | Action::LayerOnWithModifier(_, _) => {
            true
        }
        _ => false,
    }
}

const _: () = core::assert!(core::mem::size_of::<Option<StickyEntry>>() <= 24);
