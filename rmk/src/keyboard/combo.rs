use embassy_time::Instant;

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
    fn trigger_delayed_combo(&mut self, member: Option<KeyboardEventSource>) -> bool {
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
            self.fire_combo(idx, self.input_time);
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
                let consumed = key.state == KeyState::WaitingCombo && state.member(key.source).is_some();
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
        self.held_buffer
            .push(HeldKey::new(source, output, KeyState::queued(true), at, order));
    }

    /// Match an input on its arrival layer. Returns true when the combo handler took the input.
    pub(super) fn process_combo(&mut self, mut key: HeldKey) -> bool {
        let KeyState::Queued { pressed, combo } = key.state else {
            unreachable!()
        };
        let source = key.source;
        let layer = combo.unwrap_or_else(|| self.keymap.active_layer());
        let idle = self.keymap.combo_prior_idle_time();
        // Wait for older presses in the idle interval, keeping their releases in order too.
        let keys = &self.held_buffer.keys;
        if combo.is_none()
            && !keys.is_full()
            && let Some(gap) = idle
        {
            let wait = keys.iter().any(|k| match k.state {
                KeyState::Queued { pressed: true, .. } if pressed => key.time.saturating_duration_since(k.time) < gap,
                KeyState::Queued { combo: Some(_), .. } => k.source == source,
                _ => false,
            });
            if wait {
                key.state = KeyState::Queued {
                    pressed,
                    combo: Some(layer),
                };
                self.held_buffer.push(key);
                return true;
            }
        }
        if !pressed {
            self.trigger_delayed_combo(Some(source));
            if self.release_triggered_combos(source, key.time) {
                return true;
            }
        }

        let can_start = pressed
            && (key.time < self.last_press_decided
                || idle.is_none_or(|gap| key.time.saturating_duration_since(self.last_press_time) >= gap));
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
        if size > 0 {
            key.state = KeyState::WaitingCombo;
            key.reread_layer |= self.macro_holds_queue;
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
                .any(|k| k.source == source && k.state == KeyState::WaitingCombo);
        if waiting || !duplicate {
            if pressed {
                self.trigger_delayed_combo(None);
            }
            self.dispatch_combos(None);
        }
        // Unmatched deferred input still waits its turn behind older events.
        if combo.is_some() {
            key.state = KeyState::queued(pressed);
            key.reread_layer = pressed;
            self.held_buffer.push(key);
            return true;
        }
        false
    }

    /// Retry the remaining outputs in their original position once there is room.
    pub(super) fn resume_combo_release(&mut self) {
        if !self.held_buffer.keys.is_full()
            && let Some((source, at)) = self.paused_combo_release.take()
        {
            self.release_triggered_combos(source, at);
        }
    }

    /// Release `source` from every combo. Overlapping triggered combos can each fully unwind on
    /// the same key (e.g. `M+,` and `,+.` sharing Comma), so each one queues its output release.
    /// A triggered combo whose release doesn't fit in the full buffer keeps `source` for a later
    /// call. Returns whether a triggered combo owns this release.
    fn release_triggered_combos(&mut self, source: KeyboardEventSource, at: Instant) -> bool {
        let mut owned = false;
        self.keymap.with_combo_states(|combos, states| {
            for i in 0..MAX_COMBOS {
                let Some(Combo(combo)) = &combos[i] else { continue };
                if states[i].is_triggered && states[i].member(source).is_some() && self.held_buffer.keys.is_full() {
                    self.paused_combo_release = Some((source, at));
                    owned = true;
                    continue;
                }
                if let Some(release_output) = states[i].release(source) {
                    owned = true;
                    if release_output {
                        debug!("[Combo] {:?} is released", combo.output);
                        self.held_buffer
                            .push(HeldKey::input(KeyboardEvent::combo(i as u8, false), combo.output, at));
                    }
                }
            }
        });
        owned
    }

    /// Replay unmatched presses. On timeout leave unrelated candidates alone.
    pub(super) fn dispatch_combos(&mut self, expired: Option<HeldKey>) {
        if let Some(key) = expired
            && self.trigger_delayed_combo(Some(key.source))
        {
            return;
        }
        for key in &mut self.held_buffer.keys {
            if key.state == KeyState::WaitingCombo && expired.is_none_or(|k| k.source == key.source) {
                key.state = KeyState::queued(true);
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
