use embassy_time::Instant;
use rmk_types::modifier::ModifierCombination;

use crate::event::KeyboardEvent;
use crate::keyboard::Keyboard;

/// State machine for one shot keys
#[derive(Default)]
pub enum OneShotState<T> {
    /// First one shot key press
    Initial(T),
    /// One shot key was released before any other key, normal one shot behavior
    Single(T),
    /// Another key was pressed before one shot key was released, treat as a normal modifier/layer
    Held(T),
    /// One shot inactive
    #[default]
    None,
}

impl<T> OneShotState<T> {
    /// Get the current one shot value if any
    pub fn value(&self) -> Option<&T> {
        match self {
            OneShotState::Initial(v) | OneShotState::Single(v) | OneShotState::Held(v) => Some(v),
            OneShotState::None => None,
        }
    }
}

impl<'a> Keyboard<'a> {
    pub(crate) async fn process_action_osm(&mut self, new_modifiers: ModifierCombination, event: KeyboardEvent) {
        let activate_on_keypress = self.keymap.one_shot_modifiers_config().activate_on_keypress;

        // Update one shot state
        if event.pressed {
            if matches!(self.osm_state, OneShotState::Single(_)) {
                // A key pressed while the one-shot is armed isn't counted; remember
                // it so its release doesn't consume another key's overlapping bit.
                if self.osm_armed_sources.push(event.source).is_err() {
                    error!("OSM armed press buffer overflowed, dropping {:?}", event.source);
                }
            } else {
                let modifier_bits = new_modifiers.into_bits();
                for (bit, count) in self.osm_modifier_counts.iter_mut().enumerate() {
                    if modifier_bits & (1 << bit) != 0 {
                        *count = count.saturating_add(1);
                    }
                }
            }

            // Any pending expiry deadline belongs to a previous `Single` state; the
            // matching release re-arms a fresh one if the state stays `Single`.
            self.osm_deadline = None;
            let mut was_active = false;
            // Add new modifier combination to existing one shot or init if none
            self.osm_state = match self.osm_state {
                OneShotState::None => OneShotState::Initial(new_modifiers),
                OneShotState::Initial(cur_modifiers) => OneShotState::Initial(cur_modifiers | new_modifiers),
                OneShotState::Single(cur_modifiers) => {
                    was_active = cur_modifiers & new_modifiers == new_modifiers;

                    if was_active {
                        let result = cur_modifiers & !new_modifiers;
                        // Send report for current osm_state modifiers
                        self.send_keyboard_report_with_resolved_modifiers(true).await;

                        if result.into_bits() == 0 {
                            OneShotState::None
                        } else {
                            OneShotState::Single(result)
                        }
                    } else {
                        OneShotState::Single(cur_modifiers | new_modifiers)
                    }
                }
                OneShotState::Held(cur_modifiers) => OneShotState::Held(cur_modifiers | new_modifiers),
            };

            self.update_osl(event);

            // Send report for updated osm_state modifiers
            if was_active || activate_on_keypress {
                self.send_keyboard_report_with_resolved_modifiers(true).await;
            }
        } else {
            // Keys pressed while the one-shot was armed were never counted, so
            // their release must not decrement another key's overlapping bit.
            let armed_press =
                if let Some(index) = self.osm_armed_sources.iter().position(|source| *source == event.source) {
                    self.osm_armed_sources.remove(index);
                    true
                } else {
                    false
                };

            match self.osm_state {
                OneShotState::Initial(cur_modifiers) => {
                    if armed_press {
                        return;
                    }

                    // Only the released key stops contributing; other held OSMs
                    // keep their counts for when the one-shot is consumed.
                    let modifier_bits = new_modifiers.into_bits();
                    for (bit, count) in self.osm_modifier_counts.iter_mut().enumerate() {
                        if modifier_bits & (1 << bit) != 0 {
                            *count = count.saturating_sub(1);
                        }
                    }

                    // Released before any other key: keep the modifiers armed for the
                    // next keypress. Expiry is deadline-driven from `run()`, so the
                    // keyboard task keeps serving other events in the meantime.
                    self.osm_state = OneShotState::Single(cur_modifiers);
                    self.osm_deadline = Some(Instant::now() + self.keymap.one_shot_timeout());
                }
                OneShotState::Single(cur_modifiers) => {
                    self.osm_state = OneShotState::Single(cur_modifiers);
                    self.osm_deadline = Some(Instant::now() + self.keymap.one_shot_timeout());
                }
                OneShotState::Held(cur_modifiers) => {
                    let was_active = cur_modifiers & new_modifiers == new_modifiers;

                    if armed_press || !was_active {
                        return;
                    }

                    let modifier_bits = new_modifiers.into_bits();
                    for (bit, count) in self.osm_modifier_counts.iter_mut().enumerate() {
                        if modifier_bits & (1 << bit) != 0 {
                            *count = count.saturating_sub(1);
                        }
                    }

                    // Release modifier
                    self.update_osl(event);
                    let mut held_modifier_bits = 0;
                    for (bit, count) in self.osm_modifier_counts.iter().enumerate() {
                        if *count > 0 {
                            held_modifier_bits |= 1 << bit;
                        }
                    }
                    let remaining = cur_modifiers & ModifierCombination::from_bits(held_modifier_bits);
                    self.osm_state = if remaining.into_bits() == 0 {
                        OneShotState::None
                    } else {
                        OneShotState::Held(remaining)
                    };

                    // This sends a separate hid report with the
                    // currently registered modifiers except the
                    // one shot modifiers -> this way "releasing" them.
                    self.send_keyboard_report_with_resolved_modifiers(false).await;
                }
                _ => (),
            };
        }
    }

    pub(crate) async fn process_action_osl(&mut self, layer_num: u8, event: KeyboardEvent) {
        // Update one shot state
        if event.pressed {
            // Any pending expiry deadline belongs to a previous `Single` state
            self.osl_deadline = None;

            // Deactivate old layer if any
            if let Some(&l) = self.osl_state.value() {
                self.keymap.deactivate_layer(l);
            }

            // Update layer of one shot
            self.osl_state = match self.osl_state {
                OneShotState::None => OneShotState::Initial(layer_num),
                OneShotState::Initial(_) => OneShotState::Initial(layer_num),
                OneShotState::Single(_) => OneShotState::Single(layer_num),
                OneShotState::Held(_) => OneShotState::Held(layer_num),
            };

            // Activate new layer
            self.keymap.activate_layer(layer_num);
        } else {
            match self.osl_state {
                OneShotState::Initial(l) | OneShotState::Single(l) => {
                    // Released before any other key: keep the layer armed for the
                    // next keypress. Expiry is deadline-driven from `run()`, so the
                    // keyboard task keeps serving other events in the meantime.
                    self.osl_state = OneShotState::Single(l);
                    self.osl_deadline = Some(Instant::now() + self.keymap.one_shot_timeout());
                }
                OneShotState::Held(layer_num) => {
                    self.osl_state = OneShotState::None;
                    self.keymap.deactivate_layer(layer_num);
                }
                _ => (),
            };
        }
    }

    /// Update OSM state based on the keyboard event.
    /// Returns `true` if the OSM was consumed (transitioned from Single to None).
    pub(crate) fn update_osm(&mut self, event: KeyboardEvent) -> bool {
        match self.osm_state {
            OneShotState::Initial(m) if event.pressed => {
                self.osm_state = OneShotState::Held(m);
                false
            }
            // Consume on press so a key rolled over before this one releases doesn't
            // also see the modifier. Any OSM key still physically held remains active
            // as a regular held modifier.
            OneShotState::Single(cur_modifiers) if event.pressed => {
                // Consume the armed modifiers, but keep any OSM key that is still
                // physically held as a regular held modifier.
                let mut held_modifier_bits = 0;
                for (bit, count) in self.osm_modifier_counts.iter().enumerate() {
                    if *count > 0 {
                        held_modifier_bits |= 1 << bit;
                    }
                }
                let held = cur_modifiers & ModifierCombination::from_bits(held_modifier_bits);
                self.osm_state = if held.into_bits() == 0 {
                    OneShotState::None
                } else {
                    OneShotState::Held(held)
                };
                self.osm_deadline = None;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn update_osl(&mut self, event: KeyboardEvent) {
        match self.osl_state {
            OneShotState::Initial(l) if event.pressed => self.osl_state = OneShotState::Held(l),
            OneShotState::Single(layer_num) if !event.pressed => {
                self.osl_deadline = None;
                self.keymap.deactivate_layer(layer_num);
                self.osl_state = OneShotState::None;
            }
            _ => (),
        }
    }

    /// Fire expired one-shot deadlines: disarm timed-out one-shot modifiers and
    /// deactivate the timed-out one-shot layer. Called from `run()`'s deadline
    /// race; each deadline is re-checked against the current time, so a call
    /// before expiry is a no-op.
    pub(crate) async fn fire_oneshot_timeout(&mut self) {
        let now = Instant::now();

        if self.osm_deadline.is_some_and(|d| d <= now) {
            self.osm_deadline = None;
            self.osm_state = OneShotState::None;
            // Send release report because modifiers were reported as held on press
            if self.keymap.one_shot_modifiers_config().activate_on_keypress {
                self.send_keyboard_report_with_resolved_modifiers(false).await;
            }
        }

        if self.osl_deadline.is_some_and(|d| d <= now) {
            self.osl_deadline = None;
            // Deactivate the stored layer, not the triggering event's layer
            if let OneShotState::Single(l) = self.osl_state {
                self.keymap.deactivate_layer(l);
            }
            self.osl_state = OneShotState::None;
        }
    }
}
