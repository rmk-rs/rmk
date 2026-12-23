use embassy_time::Instant;
use rmk_types::modifier::ModifierCombination;

use crate::event::KeyboardEvent;
use crate::keyboard::Keyboard;

/// State machine for one shot keys
#[derive(Default)]
pub enum OneShotState<T> {
    /// First one shot key press
    Initial(T),
    /// Armed one-shot with no expiry timer (e.g. a second one-shot key is held down)
    Single(T),
    /// One shot key was released before any other key; armed until the expiry deadline
    Armed(T, Instant),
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
            OneShotState::Initial(v) | OneShotState::Single(v) | OneShotState::Armed(v, _) | OneShotState::Held(v) => {
                Some(v)
            }
            OneShotState::None => None,
        }
    }

    pub(super) fn is_armed(&self) -> bool {
        matches!(self, OneShotState::Single(_) | OneShotState::Armed(_, _))
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            OneShotState::Armed(_, d) => Some(*d),
            _ => None,
        }
    }
}

impl<'a> Keyboard<'a> {
    pub(super) fn one_shot_modifiers(&self, pressed: bool) -> ModifierCombination {
        // With `activate_on_keypress` the host already holds a pending one-shot, so release reports keep it.
        let pending_sent = pressed || self.keymap.one_shot_modifiers_config().activate_on_keypress;
        match self.osm_state {
            OneShotState::Held(mods) => mods,
            OneShotState::Initial(mods) | OneShotState::Single(mods) | OneShotState::Armed(mods, _) if pending_sent => {
                mods
            }
            _ => ModifierCombination::default(),
        }
    }

    pub(super) async fn process_action_osm(&mut self, new_modifiers: ModifierCombination, event: KeyboardEvent) {
        self.update_osl(event);
        let activate_on_keypress = self.keymap.one_shot_modifiers_config().activate_on_keypress;
        let mut report = None;

        // Update one shot state
        if event.pressed {
            let mut was_active = false;
            // Add new modifier combination to existing one shot or init if none
            self.osm_state = match self.osm_state {
                OneShotState::None => OneShotState::Initial(new_modifiers),
                OneShotState::Initial(cur_modifiers) => OneShotState::Initial(cur_modifiers | new_modifiers),
                OneShotState::Single(cur_modifiers) | OneShotState::Armed(cur_modifiers, _) => {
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

            if was_active || activate_on_keypress {
                report = Some(true);
            }
        } else {
            match self.osm_state {
                OneShotState::Initial(cur_modifiers)
                | OneShotState::Single(cur_modifiers)
                | OneShotState::Armed(cur_modifiers, _) => {
                    // Released before any other key: keep the modifiers armed for the
                    // next keypress. Expiry is deadline-driven from `run()`, so the
                    // keyboard task keeps serving other events in the meantime.
                    self.osm_state =
                        OneShotState::Armed(cur_modifiers, self.input_time + self.keymap.one_shot_timeout());
                }
                OneShotState::Held(cur_modifiers) if cur_modifiers & new_modifiers == new_modifiers => {
                    // Release modifier
                    let remaining = cur_modifiers & !new_modifiers;
                    self.osm_state = if remaining.into_bits() == 0 {
                        OneShotState::None
                    } else {
                        OneShotState::Held(remaining)
                    };
                    report = Some(false);
                }
                _ => (),
            };
        }

        if let Some(pressed) = report {
            self.send_keyboard_report_with_resolved_modifiers(pressed).await;
        }
    }

    pub(super) fn process_action_osl(&mut self, layer_num: u8, event: KeyboardEvent) {
        self.update_osm(event);
        // Update one shot state
        if event.pressed {
            // Deactivate old layer if any
            if let Some(&l) = self.osl_state.value() {
                self.keymap.deactivate_layer_if_active(l);
            }

            // Update layer of one shot
            self.osl_state = match self.osl_state {
                OneShotState::None | OneShotState::Initial(_) => OneShotState::Initial(layer_num),
                OneShotState::Single(_) | OneShotState::Armed(_, _) => OneShotState::Single(layer_num),
                OneShotState::Held(_) => OneShotState::Held(layer_num),
            };

            // Activate new layer
            self.keymap.activate_layer(layer_num);
        } else {
            match self.osl_state {
                OneShotState::Initial(l) | OneShotState::Single(l) | OneShotState::Armed(l, _) => {
                    // Released before any other key: keep the layer armed for the
                    // next keypress. Expiry is deadline-driven from `run()`, so the
                    // keyboard task keeps serving other events in the meantime.
                    self.osl_state = OneShotState::Armed(l, self.input_time + self.keymap.one_shot_timeout());
                }
                OneShotState::Held(layer_num) => {
                    self.osl_state = OneShotState::None;
                    self.keymap.deactivate_layer_if_active(layer_num);
                }
                _ => (),
            };
        }
    }

    /// Update OSL and OSM state for `event`. Returns `true` when a consumed quick-release
    /// modifier needs a second keyboard report.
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
            // also see the modifier (resolve_explicit_modifiers only applies `Single`/`Armed`
            // on the pressed report anyway, so the release report is unaffected).
            OneShotState::Single(_) | OneShotState::Armed(_, _) if event.pressed => {
                self.osm_state = OneShotState::None;
                self.keymap.one_shot_modifiers_config().quick_release
            }
            _ => false,
        }
    }

    pub(super) fn update_osl(&mut self, event: KeyboardEvent) {
        match self.osl_state {
            OneShotState::Initial(l) if event.pressed => self.osl_state = OneShotState::Held(l),
            OneShotState::Single(_) | OneShotState::Armed(_, _) if event.pressed => self.finish_osl(),
            _ => (),
        }
    }

    pub(super) fn finish_osl(&mut self) {
        if let OneShotState::Single(layer) | OneShotState::Armed(layer, _) = self.osl_state {
            self.osl_state = OneShotState::None;
            self.keymap.deactivate_layer_if_active(layer);
        }
    }

    /// The one-shot expiry, unless a key not decided yet may still use the one-shot it was
    /// pressed under.
    pub(super) fn one_shot_deadline(&self) -> Option<Instant> {
        let deadline = [self.osm_state.deadline(), self.osl_state.deadline()]
            .into_iter()
            .flatten()
            .min()?;
        (!self.held_buffer.blocks_deadline(deadline)).then_some(deadline)
    }

    /// Expire due one-shot deadlines. Returns true when an `activate_on_keypress` OSM expired and
    /// needs a modifier-release report.
    pub(super) fn expire_oneshot(&mut self, now: Instant) -> bool {
        if self.one_shot_deadline().is_none_or(|d| d > now) {
            return false;
        }
        let mut send_release = false;
        if self.osm_state.deadline().is_some_and(|d| d <= now) {
            self.osm_state = OneShotState::None;
            // Send release report because modifiers were reported as held on press
            send_release = self.keymap.one_shot_modifiers_config().activate_on_keypress;
        }

        if self.osl_state.deadline().is_some_and(|d| d <= now) {
            self.finish_osl();
        }
        send_release
    }
}
