use embassy_time::Duration;
use rmk_types::action::{Action, KeyAction};
use rmk_types::morse::{HOLD, MorseMode, MorsePattern, MorseProfile, TAP};

use crate::event::KeyboardEvent;
use crate::keyboard::Keyboard;
use crate::keyboard::held_buffer::{HeldKey, KeyState};
use crate::keymap::KeyMap;

// 'morse' is an alias for the superset of tap dance and tap hold keys, since their handling have many similarities
impl<'a> Keyboard<'a> {
    /// A morse key's own press or release. Its decision from other keys and timeouts is in `decide_morse`.
    pub(crate) async fn process_key_action_morse(&mut self, key_action: &KeyAction, event: KeyboardEvent, order: u8) {
        debug!("Processing morse keys: {:?}", event);
        let event_time = self.input_time;
        let quick = Self::quick_tap_window(self.keymap, key_action);
        if event.pressed {
            let Some(k) = self.held_buffer.find_source_mut(event.source) else {
                self.held_buffer.push(HeldKey::new(
                    event.source,
                    *key_action,
                    KeyState::Pressed(MorsePattern::default()),
                    event_time,
                    order,
                ));
                return;
            };
            k.order = order;
            let (pattern, is_after_tap) = match k.state {
                KeyState::Released(pattern) => (pattern, false),
                KeyState::QuickTap(pattern) | KeyState::EarlyFired(pattern) => (pattern, true),
                _ => return,
            };
            // Same tap and hold, but this layer's binding may name another profile
            k.action = *key_action;
            // `k.time` is the last release here. A pending pattern was sent by `decide_morse`
            // before its quick re-press, so only a post-tap entry quick-taps.
            if is_after_tap
                && pattern.is_all_taps()
                && quick.is_some_and(|window| event_time.saturating_duration_since(k.time) < window)
            {
                let tap_action = Self::action_from_pattern(self.keymap, key_action, TAP);
                if tap_action != Action::No {
                    debug!("Quick-tap fire: {:?}", tap_action);
                    k.state = KeyState::Held {
                        action: tap_action,
                        is_tap: true,
                    };
                    self.process_key_action_normal(tap_action, event).await;
                    return;
                }
            }
            // Once quick-tap is ruled out, a post-tap entry only continues into hold-after-tap.
            // It starts over if a double tap could follow, because its tap has gone out.
            k.state = KeyState::Pressed(
                if is_after_tap
                    && (Self::action_from_pattern(self.keymap, key_action, pattern.followed_by_hold()) == Action::No
                        || Self::action_from_pattern(self.keymap, key_action, pattern.followed_by_tap()) != Action::No)
                {
                    MorsePattern::default()
                } else {
                    pattern
                },
            );
            k.time = event_time;
            return;
        }

        let Some(k) = self
            .held_buffer
            .find_source_mut(event.source)
            .filter(|k| !k.state.is_after_tap())
        else {
            // Its tap went out while it was down. A one-shot layer armed before ends here.
            self.update_osl(event);
            return;
        };
        let pressed_at = k.time;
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
                let early_action = Self::check_early_fire(self.keymap, &k.action, pattern);
                // A tap goes out at the press that completed its pattern.
                self.input_time = pressed_at;
                k.time = event_time;
                if let Some(action) = final_action {
                    // A tap stays available for a quick tap.
                    if quick.is_some() && pattern.is_all_taps() && action != Action::No {
                        k.state = KeyState::QuickTap(pattern);
                    } else {
                        self.held_buffer.remove_source(event.source);
                    }
                    self.process_key_action_tap(action, press_event, event_time).await;
                } else if let Some(action) = early_action {
                    // The hold continuation has the same action, so the tap fires now.
                    k.state = KeyState::EarlyFired(pattern);
                    self.process_key_action_tap(action, press_event, event_time).await;
                } else {
                    k.state = KeyState::Released(pattern);
                    self.released_prior_press = pressed_at;
                }
            }
            KeyState::Holding(pattern) => {
                k.state = KeyState::Released(pattern);
                k.time = event_time;
                self.released_prior_press = pressed_at;
            }
            KeyState::Held { action, is_tap } => {
                // A held tap's window for a quick tap or a hold-after-tap starts at its release.
                if is_tap
                    && (quick.is_some()
                        || Self::action_from_pattern(self.keymap, key_action, TAP.followed_by_hold()) != Action::No)
                {
                    k.state = KeyState::EarlyFired(TAP);
                    k.time = event_time;
                } else {
                    self.held_buffer.remove_source(event.source);
                }
                self.process_key_action_normal(action, event).await;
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
}
