use embassy_time::{Duration, Instant};
use rmk_types::action::{Action, KeyAction};
use rmk_types::keycode::KeyCode;
use rmk_types::modifier::ModifierCombination;
use rmk_types::morse::{HOLD, MorseMode, MorsePattern, MorseProfile, TAP};

use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::keyboard::held_buffer::{HeldKey, HeldRepeat, KeyState};
use crate::keyboard::{Keyboard, ResolvedAction};
use crate::keymap::KeyMap;

/// Outcome of evaluating an undecided morse entry.
pub(super) enum MorseDecision {
    /// Still waiting for more input or timeout.
    Pending,
    /// Buffer state changed (`Pressed -> Holding`), nothing to dispatch.
    Updated,
    /// Resolved to an action ready for dispatch.
    Dispatch(ResolvedAction),
}

// Morse covers tap-hold, tap-dance, and full morse keys under one state machine.
impl<'a> Keyboard<'a> {
    pub(super) fn morse_deadline(&self, k: &HeldKey) -> Option<Instant> {
        let keymap = self.keymap;
        let dur = match k.state {
            KeyState::AutoShift(_) | KeyState::AutoShiftRepeat(_) => {
                Duration::from_millis(keymap.auto_shift_config().timeout_ms as u64)
            }
            KeyState::Pressed(_) => Self::morse_timeout(keymap, &k.action, true),
            KeyState::Released(_) => Self::morse_timeout(keymap, &k.action, false),
            KeyState::QuickTap => Self::quick_tap_window(keymap, &k.action).unwrap_or_default(),
            KeyState::EarlyFired(_) => Self::morse_timeout(keymap, &k.action, false)
                .max(Self::quick_tap_window(keymap, &k.action).unwrap_or_default()),
            _ => return None,
        };
        let deadline = k.time + dur;
        // Own input already pending before the deadline decides the key instead of a timeout.
        let keys = &self.held_buffer.keys;
        let pending = keys
            .iter()
            .any(|q| q.source == k.source && q.time < deadline && q.state.is_pending());
        (!pending).then_some(deadline)
    }

    /// End earlier tap windows on another key's press and identify any unfinished dance
    /// whose binding changed.
    pub(super) fn previous_morse(&mut self, key: &HeldKey, action: KeyAction) -> Option<usize> {
        let keys = &mut self.held_buffer.keys;
        for k in keys.iter_mut() {
            if k.source != key.source
                && let KeyState::Held { repeat, .. } = &mut k.state
            {
                *repeat = HeldRepeat::None;
            }
        }
        keys.retain(|k| !k.state.is_after_tap() || k.source == key.source && k.action == action);
        keys.iter()
            .position(|k| k.source == key.source && matches!(k.state, KeyState::Released(_)) && k.action != action)
    }

    /// A morse key's own press or release (and release of active Auto Shift entries).
    /// Decisions from other keys and timeouts are in `decide_morse`.
    pub(super) fn process_key_action_morse(
        &mut self,
        key_action: &KeyAction,
        event: KeyboardEvent,
        event_time: Instant,
        order: u8,
    ) -> Option<ResolvedAction> {
        debug!("Processing morse keys: {:?}", event);
        if event.pressed {
            let source = event.source;
            let previous = self.held_buffer.find_source(source);
            let prev_state = previous.map(|k| k.state);
            let (pattern, after_tap) = match prev_state {
                None => (MorsePattern::default(), false),
                Some(KeyState::Released(p)) => (p, false),
                Some(KeyState::QuickTap) => (TAP, true),
                Some(KeyState::EarlyFired(p)) => (p, true),
                _ => return None,
            };
            let within_quick = previous.is_some_and(|k| {
                Self::quick_tap_window(self.keymap, key_action)
                    .is_some_and(|w| event_time.saturating_duration_since(k.time) < w)
            });
            let flow = (previous.is_none() || after_tap && !within_quick)
                && Self::is_flow_tap_enabled(self.keymap, key_action)
                && event_time
                    .checked_duration_since(self.last_press_time)
                    .is_some_and(|idle| idle < self.keymap.morse_prior_idle_time());

            // Both flow tap and quick tap hold the resolved tap until release.
            self.held_buffer.remove_source(source);
            if flow || after_tap && within_quick && pattern == TAP {
                let action = Self::action_from_pattern(self.keymap, key_action, TAP);
                if flow || action != Action::No {
                    let repeat = if action != Action::No {
                        HeldRepeat::QuickTap
                    } else {
                        HeldRepeat::None
                    };
                    let state = KeyState::Held { action, repeat };
                    self.held_buffer
                        .push(HeldKey::new(source, *key_action, state, event_time, order));
                    return Some(ResolvedAction::Normal(action, event, event_time));
                }
            }

            // Only an early-fired tap continues into hold-after-tap.
            let pattern = if matches!(prev_state, Some(KeyState::QuickTap)) {
                MorsePattern::default()
            } else {
                pattern
            };
            self.held_buffer.push(HeldKey::new(
                source,
                *key_action,
                KeyState::Pressed(pattern),
                event_time,
                order,
            ));
            return None;
        }

        let k = self
            .held_buffer
            .find_source_mut(event.source)
            .filter(|k| !k.state.is_after_tap())?;
        let pressed_at = k.time;
        k.time = event_time;
        k.order = order;
        let press_event = KeyboardEvent { pressed: true, ..event };
        match k.state {
            KeyState::AutoShift(hid) => {
                if self.keymap.auto_shift_config().repeat {
                    k.state = KeyState::AutoShiftRepeat(false);
                } else {
                    self.held_buffer.remove_source(event.source);
                }
                Some(ResolvedAction::Tap(
                    Action::Key(KeyCode::Hid(hid)),
                    press_event,
                    pressed_at,
                    event_time,
                ))
            }
            KeyState::Pressed(pattern) => {
                // A hold or an interrupted press is decided in `decide_morse`, so this press is a tap.
                let pattern = Self::tap_pattern(self.keymap, &k.action, pattern);
                let final_action = Self::try_predict_final_action(self.keymap, &k.action, pattern);
                let early = Self::check_early_fire(self.keymap, &k.action, pattern);
                if let Some(action) = final_action.or(early) {
                    if final_action.is_none() {
                        k.state = KeyState::EarlyFired(pattern);
                    } else if pattern == TAP
                        && action != Action::No
                        && Self::quick_tap_window(self.keymap, &k.action).is_some()
                    {
                        k.state = KeyState::QuickTap;
                    } else {
                        self.held_buffer.remove_source(event.source);
                    }
                    Some(ResolvedAction::Tap(action, press_event, pressed_at, event_time))
                } else {
                    k.state = KeyState::Released(pattern);
                    self.released_prior_press = pressed_at;
                    None
                }
            }
            KeyState::Holding(pattern) => {
                k.state = KeyState::Released(pattern);
                self.released_prior_press = pressed_at;
                None
            }
            KeyState::Held { action, repeat } => {
                // A held tap's repeat/quick-tap window starts at its release.
                match repeat {
                    HeldRepeat::AutoShiftPlain | HeldRepeat::AutoShiftShifted
                        if self.keymap.auto_shift_config().repeat =>
                    {
                        k.state = KeyState::AutoShiftRepeat(repeat == HeldRepeat::AutoShiftShifted);
                    }
                    HeldRepeat::QuickTap
                        if action != Action::No && Self::quick_tap_window(self.keymap, &k.action).is_some() =>
                    {
                        k.state = KeyState::QuickTap;
                    }
                    _ => {
                        self.held_buffer.remove_source(event.source);
                    }
                }
                (action != Action::No).then_some(ResolvedAction::Normal(action, event, event_time))
            }
            _ => None,
        }
    }

    /// Advance `pattern` by one tap, restarting at `TAP` once past every configured pattern
    /// (for example, re-tapping an early-fired key with no double-tap binding).
    fn tap_pattern(keymap: &KeyMap, key_action: &KeyAction, pattern: MorsePattern) -> MorsePattern {
        let tap = pattern.followed_by_tap();
        if let KeyAction::Morse(idx) = key_action
            && keymap
                .get_morse(*idx as usize)
                .is_some_and(|morse| !morse.has_pattern_or_continuation(tap))
        {
            TAP
        } else {
            tap
        }
    }

    pub fn action_from_pattern(keymap: &KeyMap, key_action: &KeyAction, pattern: MorsePattern) -> Action {
        match key_action {
            KeyAction::TapHold(tap_action, hold_action, _) => match pattern {
                TAP => *tap_action,
                HOLD => *hold_action,
                _ => Action::No,
            },
            KeyAction::Morse(idx) => keymap
                .get_morse(*idx as usize)
                .map(|morse| morse.get(pattern).unwrap_or(Action::No))
                .unwrap_or(Action::No),
            _ => Action::No,
        }
    }

    /// A profile setting as configured on the key itself, else on the default profile.
    fn profile_setting<T>(
        keymap: &KeyMap,
        key_action: &KeyAction,
        setting: impl Fn(MorseProfile) -> Option<T>,
    ) -> Option<T> {
        keymap
            .key_morse_profile(key_action)
            .and_then(&setting)
            .or_else(|| setting(keymap.morse_default_profile()))
    }

    pub fn quick_tap_window(keymap: &KeyMap, key_action: &KeyAction) -> Option<Duration> {
        Self::profile_setting(keymap, key_action, MorseProfile::quick_tap_timeout_ms)
            .filter(|&t| t > 0)
            .map(|t| Duration::from_millis(t as u64))
    }

    pub fn morse_timeout(keymap: &KeyMap, key_action: &KeyAction, hold_timeout_needed: bool) -> Duration {
        let timeout = if hold_timeout_needed {
            Self::profile_setting(keymap, key_action, MorseProfile::hold_timeout_ms)
        } else {
            Self::profile_setting(keymap, key_action, MorseProfile::gap_timeout_ms)
        };
        Duration::from_millis(timeout.unwrap_or(250) as u64)
    }

    /// Effective [`MorseMode`] for `key_action`, falling back to the default profile and
    /// [`MorseMode::Normal`].
    pub fn tap_hold_mode(keymap: &KeyMap, key_action: &KeyAction) -> MorseMode {
        Self::profile_setting(keymap, key_action, MorseProfile::mode).unwrap_or(MorseMode::Normal)
    }

    pub fn is_unilateral_tap_enabled(keymap: &KeyMap, key_action: &KeyAction) -> bool {
        Self::profile_setting(keymap, key_action, MorseProfile::unilateral_tap).unwrap_or(false)
    }

    pub fn is_flow_tap_enabled(keymap: &KeyMap, key_action: &KeyAction) -> bool {
        Self::profile_setting(keymap, key_action, MorseProfile::enable_flow_tap)
            .unwrap_or_else(|| keymap.morse_enable_flow_tap())
    }

    /// Checks if the given pattern can fire its action early even though longer
    /// continuations exist. Returns Some(action) when the hold continuation has
    /// the same action and the tap continuation is not configured.
    pub fn check_early_fire(keymap: &KeyMap, key_action: &KeyAction, pattern: MorsePattern) -> Option<Action> {
        match key_action {
            KeyAction::Morse(idx) => {
                let morse = keymap.get_morse(*idx as usize)?;
                if morse.can_fire_early(pattern) {
                    morse.get(pattern)
                } else {
                    None
                }
            }
            _ => None, // TapHold already handles prediction in try_predict_final_action
        }
    }

    /// Returns `Some(action)` when `pattern_start` uniquely determines the final action.
    pub fn try_predict_final_action(
        keymap: &KeyMap,
        key_action: &KeyAction,
        pattern_start: MorsePattern,
    ) -> Option<Action> {
        match key_action {
            KeyAction::TapHold(tap_action, hold_action, _) => {
                if pattern_start.last_is_hold() {
                    Some(*hold_action)
                } else {
                    Some(*tap_action)
                }
            }
            KeyAction::Morse(idx) => keymap
                .get_morse(*idx as usize)
                .and_then(|td| td.try_predict_final_action(pattern_start)),
            _ => None,
        }
    }

    /// Next queued input that can advance the undecided morse key at `h` while it is pending.
    /// Lets earlier releases drain while in `Released`; otherwise returns the key's own queued
    /// edge unless a `WaitingCombo` precedes it.
    pub(super) fn next_morse_input(&self, h: usize, front: Option<usize>) -> Option<usize> {
        let keys = &self.held_buffer.keys;
        let own = keys.iter().position(|k| k.queued_from(keys[h].source))?;
        if keys[..own]
            .iter()
            .skip(h + 1)
            .any(|k| matches!(k.state, KeyState::WaitingCombo))
        {
            return None;
        }
        if matches!(keys[h].state, KeyState::Released(_))
            && !front.is_some_and(|i| matches!(keys[i].state, KeyState::Queued(true)))
        {
            return front;
        }
        Some(own)
    }

    /// Decide the undecided morse key at `self.held_buffer.keys[h]` from the input queued after
    /// it, or from its timeout (or `force_at` when forced). Returns [`MorseDecision::Pending`]
    /// while it waits; its own next input then goes first.
    pub(super) fn decide_morse(&mut self, h: usize, force_at: Option<Instant>) -> MorseDecision {
        let key = &self.held_buffer.keys[h];
        let (auto_shift, pattern) = match key.state {
            KeyState::AutoShift(hid) => (Some(hid), MorsePattern::default()),
            KeyState::Pressed(pattern) | KeyState::Holding(pattern) | KeyState::Released(pattern) => (None, pattern),
            _ => return MorseDecision::Pending,
        };
        let pressed = auto_shift.is_some() || matches!(key.state, KeyState::Pressed(_));
        let deadline = force_at.or_else(|| self.morse_deadline(key));
        let mode = if auto_shift.is_some() {
            MorseMode::Normal
        } else {
            Self::tap_hold_mode(self.keymap, &key.action)
        };
        let hold = pattern.followed_by_hold();
        let has_hold = pressed
            && mode != MorseMode::Normal
            && Self::action_from_pattern(self.keymap, &key.action, hold) != Action::No;
        let keys = &self.held_buffer.keys;
        let mut interrupted = false;
        let mut decided = None;
        let mut decided_at = key.time;
        for (i, k) in keys.iter().enumerate().skip(h + 1) {
            if deadline.is_some_and(|d| k.time >= d) {
                break;
            }
            let KeyState::Queued(k_pressed) = k.state else {
                continue;
            };
            let source = k.source;
            if !source.is_physical() && !matches!(source, KeyboardEventSource::Combo(_)) {
                continue;
            }
            if source == key.source {
                // Leave the release in the queue if another input came between the two edges.
                if !pressed {
                    return MorseDecision::Pending;
                }
                let tap = Self::tap_pattern(self.keymap, &key.action, pattern);
                if interrupted
                    || i > h + 1
                        && (auto_shift.is_some()
                            || Self::try_predict_final_action(self.keymap, &key.action, tap).is_some())
                {
                    decided = Some(tap);
                } else {
                    return MorseDecision::Pending;
                }
            } else if k_pressed {
                // Another press ends the pattern. While the key is still down, the profile picks
                // tap or hold, but a same-hand press waits for unilateral tap.
                interrupted = true;
                if !pressed {
                    decided = Some(pattern);
                } else if has_hold && mode == MorseMode::HoldOnOtherPress && !self.is_unilateral_tap(key, source) {
                    decided = Some(hold);
                }
            } else if pressed && keys[h + 1..i].iter().any(|p| p.queued_from(source)) {
                // A key tapped inside the press
                if self.is_unilateral_tap(key, source) {
                    decided = Some(Self::tap_pattern(self.keymap, &key.action, pattern));
                } else if has_hold && mode == MorseMode::PermissiveHold {
                    decided = Some(hold);
                }
            }
            if decided.is_some() {
                decided_at = k.time;
                break;
            }
        }
        let at = if decided.is_some() {
            decided_at
        } else {
            let now = Instant::now();
            if keys.is_full() || deadline.is_some_and(|d| now >= d) {
                // A full buffer can't wait, so it decides as the timeout would
                deadline.map_or(now, |d| d.min(now))
            } else {
                return MorseDecision::Pending;
            }
        };
        let pattern = match decided {
            Some(pattern) => pattern,
            None if pressed => {
                if !interrupted
                    && Self::try_predict_final_action(self.keymap, &key.action, hold).is_none()
                    && matches!(key.action, KeyAction::Morse(idx)
                        if self.keymap.get_morse(idx as usize).is_some_and(|m| m.has_pattern_or_continuation(hold)))
                {
                    // A longer pattern can still follow the hold
                    self.held_buffer.keys[h].state = KeyState::Holding(hold);
                    return MorseDecision::Updated;
                }
                hold
            }
            None => pattern,
        };
        // A typing streak counts from the key's own press, not from its release or timeout
        let released = matches!(key.state, KeyState::Released(_));
        let pressed_at = if released { self.released_prior_press } else { key.time };
        let action = match auto_shift {
            Some(hid) if pattern == HOLD => Action::KeyWithModifier(hid, ModifierCombination::LSHIFT),
            Some(hid) => Action::Key(KeyCode::Hid(hid)),
            None => Self::action_from_pattern(self.keymap, &key.action, pattern),
        };
        let event = KeyboardEvent {
            source: key.source,
            pressed: true,
        };
        if auto_shift.is_some() && pattern == HOLD {
            let cfg = self.keymap.auto_shift_config();
            if !cfg.repeat || cfg.no_auto_repeat {
                self.held_buffer.keys[h].state = KeyState::Held {
                    action: Action::No,
                    repeat: if cfg.repeat && cfg.no_auto_repeat && !interrupted {
                        HeldRepeat::AutoShiftShifted
                    } else {
                        HeldRepeat::None
                    },
                };
                return MorseDecision::Dispatch(ResolvedAction::Tap(action, event, pressed_at, at));
            }
        }
        let is_tap = pattern == TAP && action != Action::No;
        // A tapped toggle takes effect on the stroke that completes the pattern.
        if released || !pattern.last_is_hold() && matches!(action, Action::LayerToggle(_)) {
            let overlap = released && keys[..h].iter().any(|k| matches!(k.state, KeyState::Queued(false)));
            let mut stroke = self.held_buffer.keys.remove(h);
            if overlap {
                // The gap consumed our release. Put it back behind the older releases.
                self.held_buffer.push(HeldKey {
                    state: KeyState::Queued(false),
                    action: KeyAction::Single(action),
                    ..stroke
                });
            }
            if !released {
                stroke.time = at;
            }
            if is_tap
                && Self::quick_tap_window(self.keymap, &stroke.action).is_some_and(|w| stroke.time + w > at)
                && !self.held_buffer.keys.is_full()
            {
                stroke.state = KeyState::QuickTap;
                self.held_buffer.push(stroke);
            }
            if !overlap {
                return MorseDecision::Dispatch(ResolvedAction::Tap(action, event, pressed_at, at));
            }
        } else {
            // The release is already queued or will arrive later.
            let repeat = if !is_tap {
                HeldRepeat::None
            } else if auto_shift.is_some() {
                HeldRepeat::AutoShiftPlain
            } else {
                HeldRepeat::QuickTap
            };
            self.held_buffer.keys[h].state = KeyState::Held { action, repeat };
        }
        MorseDecision::Dispatch(ResolvedAction::Normal(action, event, pressed_at))
    }

    /// Whether `key` taps when a key at `source` interrupts it: unilateral tap is on and both are on the same hand.
    fn is_unilateral_tap(&self, key: &HeldKey, source: KeyboardEventSource) -> bool {
        let hand = |source| match source {
            KeyboardEventSource::Key(p) => self.keymap.hand_at(p.row as usize, p.col as usize),
            _ => rmk_types::key_position::Hand::Unknown,
        };
        !matches!(key.state, KeyState::AutoShift(_))
            && Self::is_unilateral_tap_enabled(self.keymap, &key.action)
            && hand(key.source).is_same_side(hand(source))
    }
}
