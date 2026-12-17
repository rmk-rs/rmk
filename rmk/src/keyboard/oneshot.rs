use embassy_time::Instant;
use rmk_types::modifier::ModifierCombination;

use crate::event::KeyboardEvent;
use crate::keyboard::{Keyboard, RegisteredKey};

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
    pub(super) fn one_shot_modifiers(&self, pressed: bool) -> ModifierCombination {
        match self.osm_state {
            OneShotState::Held(mods) => mods,
            OneShotState::Initial(mods) | OneShotState::Single(mods) if pressed => mods,
            _ => ModifierCombination::default(),
        }
    }

    pub(crate) async fn process_action_osm(&mut self, new_modifiers: ModifierCombination, event: KeyboardEvent) {
        self.update_osl(event);
        let activate_on_keypress = self.keymap.one_shot_modifiers_config().activate_on_keypress;

        // Update one shot state
        if event.pressed {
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

            // Send report for updated osm_state modifiers
            if was_active || activate_on_keypress {
                self.send_keyboard_report_with_resolved_modifiers(true).await;
            }
        } else {
            match self.osm_state {
                OneShotState::Initial(cur_modifiers) | OneShotState::Single(cur_modifiers) => {
                    // Released before any other key: keep the modifiers armed for the
                    // next keypress. Expiry is deadline-driven from `run()`, so the
                    // keyboard task keeps serving other events in the meantime.
                    self.osm_state = OneShotState::Single(cur_modifiers);
                    self.osm_deadline = Some(self.input_time + self.keymap.one_shot_timeout());
                }
                OneShotState::Held(cur_modifiers) => {
                    let was_active = cur_modifiers & new_modifiers == new_modifiers;

                    if !was_active {
                        return;
                    }

                    // Release modifier
                    let remaining = cur_modifiers & !new_modifiers;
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
        self.update_osm(event);
        // Update one shot state
        if event.pressed {
            // Any pending expiry deadline belongs to a previous `Single` state
            self.osl_deadline = None;

            // Deactivate old layer if any
            if let Some(&l) = self.osl_state.value() {
                self.process_action_layer_switch(l, false);
            }

            // Update layer of one shot
            self.osl_state = match self.osl_state {
                OneShotState::None | OneShotState::Initial(_) => OneShotState::Initial(layer_num),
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
                    self.osl_deadline = Some(self.input_time + self.keymap.one_shot_timeout());
                }
                OneShotState::Held(layer_num) => {
                    self.osl_state = OneShotState::None;
                    self.process_action_layer_switch(layer_num, event.pressed);
                }
                _ => (),
            };
        }
    }

    /// A consumed quick-release modifier needs a second keyboard report.
    pub(super) fn update_oneshot(&mut self, event: KeyboardEvent) -> bool {
        self.update_osl(event);
        self.update_osm(event)
    }

    fn update_osm(&mut self, event: KeyboardEvent) -> bool {
        match self.osm_state {
            OneShotState::Initial(m) if event.pressed => {
                self.osm_state = OneShotState::Held(m);
                false
            }
            // Consume on press so a key rolled over before this one releases doesn't
            // also see the modifier (resolve_explicit_modifiers only applies `Single`
            // on the pressed report anyway, so the release report is unaffected).
            OneShotState::Single(_) if event.pressed => {
                self.osm_state = OneShotState::None;
                self.osm_deadline = None;
                self.keymap.one_shot_modifiers_config().quick_release
            }
            _ => false,
        }
    }

    pub(super) fn track_osl_output(&self, key: &mut RegisteredKey) {
        // The key that used the layer also ends it on release.
        if key.is_key() && matches!(self.osl_state, OneShotState::Single(_)) {
            key.report_only = false;
        }
    }

    pub(super) fn update_osl(&mut self, event: KeyboardEvent) {
        match self.osl_state {
            OneShotState::Initial(l) if event.pressed => self.osl_state = OneShotState::Held(l),
            OneShotState::Single(_) if !event.pressed && !self.held_buffer.release_pending(event.source) => {
                self.finish_osl();
            }
            _ => (),
        }
    }

    pub(super) fn finish_osl(&mut self) {
        if let OneShotState::Single(layer) = self.osl_state {
            self.osl_deadline = None;
            self.osl_state = OneShotState::None;
            self.process_action_layer_switch(layer, false);
        }
    }

    /// The one-shot expiry, unless a key not decided yet may still use the one-shot it was
    /// pressed under.
    pub(super) fn one_shot_deadline(&self) -> Option<Instant> {
        let deadline = [self.osm_deadline, self.osl_deadline].into_iter().flatten().min()?;
        (!self.held_buffer.blocks_deadline(deadline, self.macro_holds_queue)).then_some(deadline)
    }

    /// Fire expired one-shot deadlines: disarm timed-out one-shot modifiers and
    /// deactivate the timed-out one-shot layer. Called from `run()`'s deadline
    /// race; each deadline is re-checked against the current time, so a call
    /// before expiry is a no-op.
    pub(super) async fn fire_oneshot_timeout(&mut self, now: Instant) {
        if self.one_shot_deadline().is_none_or(|d| d > now) {
            return;
        }
        if self.osm_deadline.is_some_and(|d| d <= now) {
            self.osm_deadline = None;
            self.osm_state = OneShotState::None;
            // Send release report because modifiers were reported as held on press
            if self.keymap.one_shot_modifiers_config().activate_on_keypress {
                self.send_keyboard_report_with_resolved_modifiers(false).await;
            }
        }

        if self.osl_deadline.is_some_and(|d| d <= now) {
            self.finish_osl();
        }
    }
}
