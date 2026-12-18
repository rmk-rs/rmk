use embassy_time::{Duration, Instant};
use rmk_types::action::{Action, KeyAction};
use rmk_types::morse::{HOLD, MorseMode, MorsePattern, MorseProfile, TAP};

use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::keyboard::Keyboard;
use crate::keyboard::held_buffer::{HeldKey, KeyState};
use crate::keymap::KeyMap;

// 'morse' is an alias for the superset of tap dance and tap hold keys, since their handling have many similarities
impl<'a> Keyboard<'a> {
    pub(super) fn morse_deadline(&self, k: &HeldKey) -> Option<Instant> {
        let keymap = self.keymap;
        let dur = match k.state {
            KeyState::Pressed(_) => Self::morse_timeout(keymap, &k.action, true),
            KeyState::Released(_) => Self::morse_timeout(keymap, &k.action, false),
            KeyState::QuickTap(_) => Self::quick_tap_window(keymap, &k.action).unwrap_or_default(),
            KeyState::EarlyFired(_) => Self::morse_timeout(keymap, &k.action, false)
                .max(Self::quick_tap_window(keymap, &k.action).unwrap_or_default()),
            _ => return None,
        };
        let deadline = k.time + dur;
        // Own input already pending before the deadline decides the key instead of a timeout.
        let keys = &self.held_buffer.keys;
        let pending = keys.iter().any(|q| {
            q.source == k.source
                && q.time < deadline
                && if k.state.is_after_tap() {
                    q.state.is_pending()
                } else {
                    q.queued_from(k.source)
                }
        });
        (!pending).then_some(deadline)
    }

    /// End earlier tap windows on another key's press and identify any unfinished dance
    /// whose binding changed.
    pub(super) fn previous_morse(&mut self, key: &HeldKey, action: KeyAction) -> Option<usize> {
        let keys = &mut self.held_buffer.keys;
        for k in keys.iter_mut() {
            if k.source != key.source
                && let KeyState::Held { is_tap, .. } = &mut k.state
            {
                *is_tap = false;
            }
        }
        keys.retain(|k| !k.state.is_after_tap() || k.source == key.source && k.action == action);
        keys.iter()
            .position(|k| k.source == key.source && matches!(k.state, KeyState::Released(_)) && k.action != action)
    }

    /// A morse key's own press or release. Its decision from other keys and timeouts is in `decide_morse`.
    pub(crate) async fn process_key_action_morse(&mut self, key_action: &KeyAction, event: KeyboardEvent, order: u8) {
        debug!("Processing morse keys: {:?}", event);
        let event_time = self.input_time;
        if event.pressed {
            let source = event.source;
            let previous = self.held_buffer.find_source(source);
            let (mut pattern, after_tap) = match previous.map(|k| k.state) {
                None => (MorsePattern::default(), false),
                Some(KeyState::Released(p)) => (p, false),
                Some(KeyState::QuickTap(p) | KeyState::EarlyFired(p)) => (p, true),
                _ => return,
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
            if flow || after_tap && within_quick && pattern.is_all_taps() {
                let action = Self::action_from_pattern(self.keymap, key_action, TAP);
                if flow || action != Action::No {
                    let state = KeyState::Held { action, is_tap: true };
                    self.held_buffer
                        .push(HeldKey::new(source, *key_action, state, event_time, order));
                    self.process_key_action_normal(action, event, event_time).await;
                    return;
                }
            }

            // An already emitted tap can only continue into hold-after-tap.
            if after_tap
                && (Self::action_from_pattern(self.keymap, key_action, pattern.followed_by_hold()) == Action::No
                    || Self::action_from_pattern(self.keymap, key_action, pattern.followed_by_tap()) != Action::No)
            {
                pattern = MorsePattern::default();
            }
            self.held_buffer.push(HeldKey::new(
                source,
                *key_action,
                KeyState::Pressed(pattern),
                event_time,
                order,
            ));
            return;
        }

        let Some(k) = self
            .held_buffer
            .find_source_mut(event.source)
            .filter(|k| !k.state.is_after_tap())
        else {
            return;
        };
        let quick = Self::quick_tap_window(self.keymap, key_action).is_some();
        let pressed_at = k.time;
        k.time = event_time;
        k.order = order;
        let press_event = KeyboardEvent { pressed: true, ..event };
        match k.state {
            KeyState::Pressed(pattern) => {
                // A hold or an interrupted press is decided in `decide_morse`, so this press is a
                // tap. Past every configured pattern, e.g. re-tapping an early-fired key, it starts over.
                let mut pattern = pattern.followed_by_tap();
                if let KeyAction::Morse(idx) = k.action
                    && self
                        .keymap
                        .get_morse(idx as usize)
                        .is_some_and(|morse| !morse.has_pattern_or_continuation(pattern))
                {
                    pattern = TAP;
                }
                let final_action = Self::try_predict_final_action(self.keymap, &k.action, pattern);
                let early = Self::check_early_fire(self.keymap, &k.action, pattern);
                self.input_time = pressed_at;
                if let Some(action) = final_action.or(early) {
                    if final_action.is_none() {
                        k.state = KeyState::EarlyFired(pattern);
                    } else if quick && pattern.is_all_taps() && action != Action::No {
                        k.state = KeyState::QuickTap(pattern);
                    } else {
                        self.held_buffer.remove_source(event.source);
                    }
                    self.process_key_action_tap(action, press_event, event_time).await;
                } else {
                    k.state = KeyState::Released(pattern);
                    self.released_prior_press = pressed_at;
                }
            }
            KeyState::Holding(pattern) => {
                k.state = KeyState::Released(pattern);
                self.released_prior_press = pressed_at;
            }
            KeyState::Held { action, is_tap } => {
                // A held tap's window for a quick tap or a hold-after-tap starts at its release.
                if is_tap
                    && (quick
                        || Self::action_from_pattern(self.keymap, key_action, TAP.followed_by_hold()) != Action::No)
                {
                    k.state = KeyState::EarlyFired(TAP);
                } else {
                    self.held_buffer.remove_source(event.source);
                }
                self.process_key_action_normal(action, event, event_time).await;
            }
            _ => {}
        }
    }

    pub fn action_from_pattern(keymap: &KeyMap, keyAction: &KeyAction, pattern: MorsePattern) -> Action {
        match keyAction {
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

    /// Decides and returns the morse mode
    /// based on configuration for the given key action / key position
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

    //returns Some(action) if the ending of the given pattern can be "predicted" (unique)
    pub fn try_predict_final_action(
        keymap: &KeyMap,
        keyAction: &KeyAction,
        pattern_start: MorsePattern,
    ) -> Option<Action> {
        match keyAction {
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

    /// A new stroke may follow previous releases. A stroke's own release can decide it first.
    pub(super) fn next_morse_input(&self, h: usize, front: Option<usize>) -> Option<usize> {
        let keys = &self.held_buffer.keys;
        let own = keys.iter().position(|k| k.queued_from(keys[h].source))?;
        if keys[..own]
            .iter()
            .skip(h + 1)
            .any(|k| k.state == KeyState::WaitingCombo)
        {
            return None;
        }
        if matches!(keys[h].state, KeyState::Released(_))
            && !front.is_some_and(|i| matches!(keys[i].state, KeyState::Queued { pressed: true, .. }))
        {
            return front;
        }
        Some(own)
    }

    /// Decide the undecided morse key at `self.held_buffer.keys[h]` from the input queued after
    /// it, or from its timeout (or `self.input_time` when `force` is true). Returns false while it
    /// waits; its own next input then goes first.
    pub(super) async fn decide_morse(&mut self, h: usize, force: bool) -> bool {
        let key = &self.held_buffer.keys[h];
        let pattern = match key.state {
            KeyState::Pressed(pattern) | KeyState::Holding(pattern) | KeyState::Released(pattern) => pattern,
            KeyState::QuickTap(_) | KeyState::EarlyFired(_) => {
                self.held_buffer.keys.remove(h);
                return true;
            }
            _ => return false,
        };
        let pressed = matches!(key.state, KeyState::Pressed(_));
        let deadline = if force {
            Some(self.input_time)
        } else {
            self.morse_deadline(key)
        };
        let mode = Self::tap_hold_mode(self.keymap, &key.action);
        let keys = &self.held_buffer.keys;
        let mut interrupted = false;
        let mut decided = None;
        let mut decided_at = key.time;
        for (i, k) in keys.iter().enumerate().skip(h + 1) {
            if deadline.is_some_and(|d| k.time >= d) {
                break;
            }
            let KeyState::Queued { pressed: k_pressed, .. } = k.state else {
                continue;
            };
            let source = k.source;
            if !source.is_physical() && !matches!(source, KeyboardEventSource::Combo(_)) {
                continue;
            }
            if source == key.source {
                // Leave the release in the queue if another input came between the two edges.
                let tap = pattern.followed_by_tap();
                if pressed
                    && (interrupted
                        || i > h + 1 && Self::try_predict_final_action(self.keymap, &key.action, tap).is_some())
                {
                    decided = Some(tap);
                } else if !pressed
                    && pattern.is_all_taps()
                    && Self::quick_tap_window(self.keymap, &key.action).is_some_and(|w| k.time < key.time + w)
                    && Self::action_from_pattern(self.keymap, &key.action, TAP) != Action::No
                {
                    decided = Some(pattern);
                } else {
                    return false;
                }
            } else if k_pressed {
                // Another press ends the pattern. While the key is still down, the profile picks
                // tap or hold, but a same-hand press waits for unilateral tap.
                interrupted = true;
                if !pressed {
                    decided = Some(pattern);
                } else if mode == MorseMode::HoldOnOtherPress && !self.is_unilateral_tap(key, source) {
                    decided = Some(pattern.followed_by_hold());
                }
            } else if pressed && keys[h + 1..i].iter().any(|p| p.queued_from(source)) {
                // A key tapped inside the press
                if self.is_unilateral_tap(key, source) {
                    decided = Some(pattern.followed_by_tap());
                } else if mode == MorseMode::PermissiveHold {
                    decided = Some(pattern.followed_by_hold());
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
                return false;
            }
        };
        let pattern = match decided {
            Some(pattern) => pattern,
            None if pressed => {
                let hold = pattern.followed_by_hold();
                if !interrupted
                    && Self::try_predict_final_action(self.keymap, &key.action, hold).is_none()
                    && matches!(key.action, KeyAction::Morse(idx)
                        if self.keymap.get_morse(idx as usize).is_some_and(|m| m.has_pattern_or_continuation(hold)))
                {
                    // A longer pattern can still follow the hold
                    self.held_buffer.keys[h].state = KeyState::Holding(hold);
                    return true;
                }
                hold
            }
            None => pattern,
        };
        // A typing streak counts from the key's own press, not from its release or timeout
        let released = matches!(key.state, KeyState::Released(_));
        self.input_time = if released { self.released_prior_press } else { key.time };
        // An unbound pattern falls back to the plain tap or hold
        let action = match Self::action_from_pattern(self.keymap, &key.action, pattern) {
            Action::No => Self::action_from_pattern(
                self.keymap,
                &key.action,
                if pattern.last_is_hold() { HOLD } else { TAP },
            ),
            action => action,
        };
        let event = KeyboardEvent {
            source: key.source,
            pressed: true,
        };
        let is_tap = pattern.is_all_taps();
        // A tapped toggle takes effect on the stroke that completes the pattern.
        if released || !pattern.last_is_hold() && matches!(action, Action::LayerToggle(_)) {
            let overlap = released
                && keys[..h]
                    .iter()
                    .any(|k| matches!(k.state, KeyState::Queued { pressed: false, .. }));
            let mut stroke = self.held_buffer.keys.remove(h);
            if overlap {
                // The gap consumed our release. Put it back behind the older releases.
                self.held_buffer.push(HeldKey {
                    state: KeyState::queued(false),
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
                stroke.state = KeyState::QuickTap(pattern);
                self.held_buffer.push(stroke);
            }
            if !overlap {
                self.process_key_action_tap(action, event, at).await;
                return true;
            }
        } else {
            // The release is already queued or will arrive later.
            self.held_buffer.keys[h].state = KeyState::Held {
                action,
                is_tap: is_tap && !interrupted,
            };
        }
        self.process_key_action_normal(action, event, at).await;
        true
    }

    /// Whether `key` taps when a key at `source` interrupts it: unilateral tap is on and both are on the same hand.
    fn is_unilateral_tap(&self, key: &HeldKey, source: KeyboardEventSource) -> bool {
        let hand = |source| match source {
            KeyboardEventSource::Key(p) => self.keymap.hand_at(p.row as usize, p.col as usize),
            _ => rmk_types::key_position::Hand::Unknown,
        };
        Self::is_unilateral_tap_enabled(self.keymap, &key.action) && hand(key.source).is_same_side(hand(source))
    }
}
