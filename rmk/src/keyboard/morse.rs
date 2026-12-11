use embassy_time::{Duration, Instant};
use rmk_types::action::{Action, KeyAction};
use rmk_types::morse::{HOLD, MorseMode, MorsePattern, MorseProfile, TAP};

use crate::event::KeyboardEvent;
use crate::keyboard::Keyboard;
use crate::keyboard::held_buffer::{HeldKey, KeyState};
use crate::keymap::KeyMap;

// 'morse' is an alias for the superset of tap dance and tap hold keys, since their handling have many similarities
impl<'a> Keyboard<'a> {
    /// A morse key's own press or release. Its decision from other keys and timeouts is in `decide_morse`.
    pub(crate) async fn process_key_action_morse(
        &mut self,
        key_action: &KeyAction,
        event: KeyboardEvent,
        event_time: Instant,
    ) {
        debug!("Processing morse keys: {:?}", event);
        let gap = Self::morse_timeout(self.keymap, key_action, false);
        let quick = Self::quick_tap_window(self.keymap, key_action);
        if event.pressed {
            let timeout_time = event_time + Self::morse_timeout(self.keymap, key_action, true);
            let Some(k) = self.held_buffer.find_source_mut(event.source) else {
                self.held_buffer.push(HeldKey::new(
                    event,
                    *key_action,
                    KeyState::Pressed(MorsePattern::default()),
                    event_time,
                    timeout_time,
                    self.last_press_time,
                    self.input_order,
                ));
                return;
            };
            k.order = self.input_order;
            let (KeyState::Released(pattern) | KeyState::EarlyFired(pattern)) = k.state else {
                return;
            };
            // `k.press_time` is the last release here.
            if pattern.is_all_taps()
                && quick.is_some_and(|window| event_time.saturating_duration_since(k.press_time) <= window)
            {
                let tap_action = Self::action_from_pattern(self.keymap, key_action, TAP);
                if tap_action != Action::No {
                    debug!("Quick-tap fire: {:?}", tap_action);
                    let pending = matches!(k.state, KeyState::Released(_));
                    k.state = KeyState::QuickTapped(tap_action);
                    // A pattern still waiting for its gap goes out first, so every press types once
                    if pending {
                        let action = match Self::action_from_pattern(self.keymap, key_action, pattern) {
                            Action::No => tap_action,
                            action => action,
                        };
                        self.process_key_action_tap(action, event).await;
                    }
                    self.process_key_action_normal(tap_action, event).await;
                    return;
                }
            }
            // Once quick-tap is ruled out, an early-fired tap only continues into hold-after-tap.
            // It starts over if a double tap could follow, because its tap has gone out.
            k.state = KeyState::Pressed(
                if matches!(k.state, KeyState::EarlyFired(_))
                    && (Self::action_from_pattern(self.keymap, key_action, pattern.followed_by_hold()) == Action::No
                        || Self::action_from_pattern(self.keymap, key_action, pattern.followed_by_tap()) != Action::No)
                {
                    MorsePattern::default()
                } else {
                    pattern
                },
            );
            k.press_time = event_time;
            k.timeout_time = timeout_time;
            return;
        }

        let Some(k) = self.held_buffer.find_source_mut(event.source) else {
            self.release_tapped_while_down(event).await;
            return;
        };
        let pressed_at = (k.press_time, k.order);
        k.order = self.input_order;
        let mut press_event = event;
        press_event.pressed = true;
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
                (self.input_time, self.input_order) = pressed_at;
                k.press_time = event_time;
                k.timeout_time = event_time + gap;
                if let Some(action) = final_action {
                    // A tap stays available for a quick tap.
                    if let Some(window) = quick
                        && pattern.is_all_taps()
                        && action != Action::No
                    {
                        k.state = KeyState::EarlyFired(pattern);
                        k.timeout_time = event_time + gap.max(window);
                    } else {
                        self.held_buffer.remove_source(event.source);
                    }
                    self.process_key_action_tap(action, press_event).await;
                } else if let Some(action) = early_action {
                    // The hold continuation has the same action, so the tap fires now.
                    k.state = KeyState::EarlyFired(pattern);
                    k.timeout_time = event_time + gap.max(quick.unwrap_or_default());
                    self.process_key_action_tap(action, press_event).await;
                } else {
                    k.state = KeyState::Released(pattern);
                }
            }
            KeyState::Holding(pattern) => {
                k.state = KeyState::Released(pattern);
                k.press_time = event_time;
                k.timeout_time = event_time + gap;
            }
            // A flow tap fired at the press, so its window starts now.
            KeyState::FlowTapped(action) => {
                k.state = KeyState::EarlyFired(TAP);
                k.press_time = event_time;
                k.timeout_time = event_time + gap.max(quick.unwrap_or_default());
                self.process_key_action_normal(action, event).await;
            }
            KeyState::ProcessedButReleaseNotReportedYet(action) => {
                self.held_buffer.remove_source(event.source);
                self.process_key_action_normal(action, event).await;
            }
            KeyState::QuickTapped(action) => {
                // Released, a quick tap can follow again, or continue into hold-after-tap.
                if quick.is_some()
                    || Self::action_from_pattern(self.keymap, key_action, TAP.followed_by_hold()) != Action::No
                {
                    k.state = KeyState::EarlyFired(TAP);
                    k.press_time = event_time;
                    k.timeout_time = event_time + gap.max(quick.unwrap_or_default());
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
