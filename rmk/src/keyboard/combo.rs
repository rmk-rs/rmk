use embassy_time::Instant;
use rmk_types::action::{Action, KeyAction};
use rmk_types::keycode::KeyCode;
use rmk_types::morse::TAP;

use crate::MAX_COMBOS;
pub use crate::config::behavior::Combo;
use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::keyboard::Keyboard;
use crate::keyboard::held_buffer::{HeldKey, KeyState};
use crate::keymap::combo::ComboState;

/// Combo definition shared with the host protocols.
pub type ComboConfig = rmk_types::combo::Combo;

impl Keyboard<'_> {
    /// Fire the longest complete chord when a new key interrupts it or a member is released or expires.
    fn trigger_delayed_combo(&mut self, member: Option<KeyboardEventSource>, at: Instant) -> bool {
        let delayed = self.keymap.with_combo_states(|combos, states| {
            (0..MAX_COMBOS)
                .filter_map(|i| {
                    let Combo(c) = combos[i].as_ref()?;
                    let relevant = member.is_none_or(|source| states[i].member(source).is_some());
                    (states[i].is_pending(c) && relevant).then_some((c.size(), i))
                })
                .max_by_key(|&(size, _)| size)
                .map(|(_, i)| i)
        });
        if let Some(idx) = delayed {
            self.fire_combo(idx, at);
        }
        delayed.is_some()
    }

    /// Fire the combo, consuming its captured presses and clearing shadowed combos.
    fn fire_combo(&mut self, idx: usize, mut at: Instant) {
        let mut order = u8::MAX;
        let Some(output) = self.keymap.with_combo_states(|combos, states| {
            let Combo(chord) = combos.get(idx)?.as_ref()?;
            let state = &mut states[idx];
            state.is_triggered = true;
            // The output replays at its last key's press
            self.held_buffer.keys.retain(|key| {
                let consumed = matches!(key.state, KeyState::WaitingCombo { .. }) && state.member(key.source).is_some();
                if consumed {
                    (at, order) = key.seq();
                }
                !consumed
            });

            debug!("[Combo] {:?} triggered", chord.output);
            for (combo, state) in combos.iter().zip(states) {
                if let Some(Combo(c)) = combo
                    && state.is_pending(c)
                    && c.actions.iter().any(|action| chord.contains(action))
                {
                    info!("Resetting shadowed combo: {:?}", c);
                    *state = ComboState::default();
                }
            }
            Some(chord.output)
        }) else {
            return;
        };
        let source = KeyboardEventSource::Combo(idx as u8);
        self.held_buffer.push(HeldKey::new(
            source,
            output,
            KeyState::Queued {
                pressed: true,
                reread_layer: false,
            },
            at,
            order,
        ));
    }

    /// Match an input on its arrival layer. Returns true when the combo handler took the input.
    pub(super) fn process_combo(&mut self, mut key: HeldKey, pressed: bool) -> bool {
        // The host can clear the last combo while its members are still waiting to be dispatched.
        if self.keymap.with_combos(|combos| combos.iter().all(Option::is_none))
            && !self
                .held_buffer
                .keys
                .iter()
                .any(|k| matches!(k.state, KeyState::WaitingCombo))
        {
            return false;
        }
        let source = key.source;
        let layer = self.keymap.active_layer();
        // Unwind delayed/triggered combos on release; other releases fall through to flush waiting ones.
        if !pressed {
            self.trigger_delayed_combo(Some(source), key.time);
            if self.release_triggered_combos(source, key.time) {
                return true;
            }
        }

        // Prior idle counts dispatched keys, queued plain/tapped keys, and gap-waiting dances.
        let can_start = pressed
            && !self.held_buffer.keys.is_full()
            && self.keymap.combo_prior_idle_time().is_none_or(|gap| {
                let keys = &self.held_buffer.keys;
                let last_press = keys
                    .iter()
                    .filter_map(|k| {
                        let (action, at) = match k.state {
                            KeyState::Queued { pressed: true, .. } => (
                                match k.action {
                                    KeyAction::TapHold(..) | KeyAction::Morse(_) => {
                                        let hold = Self::morse_timeout(self.keymap, &k.action, true);
                                        keys.iter()
                                            .filter(|r| {
                                                r.source == k.source
                                                    && matches!(r.state, KeyState::Queued { pressed: false, .. })
                                                    && r.seq() > k.seq()
                                            })
                                            .min_by_key(|r| r.seq())
                                            .is_some_and(|r| r.time.saturating_duration_since(k.time) < hold)
                                            .then(|| Self::action_from_pattern(self.keymap, &k.action, TAP))?
                                    }
                                    _ => k.action.to_action(),
                                },
                                k.time,
                            ),
                            KeyState::Released(p) => (
                                Self::action_from_pattern(self.keymap, &k.action, p),
                                self.released_prior_press,
                            ),
                            _ => return None,
                        };
                        matches!(action, Action::Key(KeyCode::Hid(c)) | Action::KeyWithModifier(c, _) if c.is_simple_key())
                            .then_some(at)
                    })
                    .fold(self.last_press_time, Instant::max);
                key.time.saturating_duration_since(last_press) >= gap
            });
        // Claim matching combos; a longer candidate holds back a shorter complete chord.
        // Releases fall through here only to detect duplicate owners of the same action.
        let (size, triggered, duplicate) = self.keymap.with_combo_states(|combos, states| {
            let mut longest = 0;
            let mut triggered = None;
            let mut duplicate = false;
            for (i, (combo, state)) in combos.iter().zip(states).enumerate() {
                let Some(Combo(c)) = combo else { continue };
                if state.is_triggered || pressed && c.layer.is_some_and(|l| l != layer) {
                    continue;
                }
                if can_start && state.press(c, &key.action, source) {
                    if c.size() > longest {
                        longest = c.size();
                        triggered = None;
                    }
                    if c.size() == longest && triggered.is_none() && state.is_pending(c) {
                        triggered = Some(i);
                    }
                } else if state.source_for(c, &key.action).is_some_and(|owner| owner != source) {
                    duplicate = true;
                }
            }
            (longest, triggered, duplicate)
        });
        // Hold matched presses in WaitingCombo; fire immediately if no longer chord can match.
        if size > 0 {
            let reread_layer = self.macro_holds_queue || self.held_buffer.keys.iter().any(|k| k.state.is_pending());
            key.state = KeyState::WaitingCombo { reread_layer };
            self.held_buffer.push(key);
            if let Some(i) = triggered {
                self.fire_combo(i, key.time);
            }
            return true;
        }
        // A second source for the same action passes through without displacing its owner.
        let keys = &self.held_buffer.keys;
        let waiting = !pressed
            && keys
                .iter()
                .any(|k| k.source == source && matches!(k.state, KeyState::WaitingCombo { .. }));
        if waiting || !duplicate {
            if pressed {
                self.trigger_delayed_combo(None, key.time);
            }
            self.dispatch_combos(None, key.time);
        }
        false
    }

    /// Release `source` from every combo. Overlapping triggered combos can each fully unwind on
    /// the same key (e.g. `M+,` and `,+.` sharing Comma), so each one queues its output release.
    /// When `held_buffer` is full, final releases pause in `paused_combo_release` until there is room.
    pub(super) fn release_triggered_combos(&mut self, source: KeyboardEventSource, at: Instant) -> bool {
        let mut consumed = false;
        self.keymap.with_combo_states(|combos, states| {
            for i in 0..MAX_COMBOS {
                let Some(Combo(combo)) = &combos[i] else { continue };
                let prev = states[i];
                let Some(release_output) = states[i].release(source) else {
                    continue;
                };
                consumed = true;
                if release_output {
                    if self.held_buffer.keys.is_full() {
                        states[i] = prev;
                        self.paused_combo_release = Some((source, at));
                        continue;
                    }
                    debug!("[Combo] {:?} is released", combo.output);
                    self.held_buffer
                        .push(HeldKey::input(KeyboardEvent::combo(i as u8, false), combo.output, at));
                }
            }
        });
        consumed
    }

    /// Replay unmatched presses. On timeout leave unrelated candidates alone.
    pub(super) fn dispatch_combos(&mut self, expired: Option<HeldKey>, at: Instant) {
        if let Some(key) = expired
            && self.trigger_delayed_combo(Some(key.source), at)
        {
            return;
        }
        for key in &mut self.held_buffer.keys {
            if let KeyState::WaitingCombo { reread_layer } = key.state
                && expired.is_none_or(|k| k.source == key.source)
            {
                key.state = KeyState::Queued {
                    pressed: true,
                    reread_layer,
                };
            }
        }
        self.keymap.with_combo_states(|combos, states| {
            for (combo, state) in combos.iter().zip(states) {
                if let Some(Combo(c)) = combo
                    && !state.is_triggered
                    && expired.is_none_or(|k| c.contains(&k.action))
                {
                    *state = ComboState::default();
                }
            }
        });
    }
}
