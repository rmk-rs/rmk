use rmk_types::action::{Action, KeyAction};
use rmk_types::fork::StateBits;
use rmk_types::keycode::HidKeyCode;
use rmk_types::led_indicator::LedIndicator;
use rmk_types::modifier::ModifierCombination;
use rmk_types::mouse_button::MouseButtons;

use crate::MAX_FORKS;
use crate::event::KeyboardEventSource;
use crate::keyboard::Keyboard;
use crate::state::LOCK_LED_STATES;

#[derive(Copy, Clone, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ActiveFork {
    pub(super) hidden: ModifierCombination, // modifiers actually hidden when the chain activated
    pub(crate) replacement: KeyAction,      // the final replacement decision of the full fork chain
    suppress: ModifierCombination,          // aggregate the chain's match_any modifiers here
    pub(super) source: KeyboardEventSource, // source of the triggering key
}

impl Keyboard<'_> {
    pub(super) fn active_fork(&self, source: KeyboardEventSource) -> Option<&ActiveFork> {
        self.fork_states.iter().flatten().find(|f| f.source == source)
    }

    /// Compute a single fork chain. The caller installs it once the previous binding has ended.
    // Not inlined: keeps the `used` scratch array and fork scan loop out of `process_queued`'s poll frame.
    #[inline(never)]
    pub(super) fn resolve_fork(
        &self,
        trigger: KeyAction,
        source: KeyboardEventSource,
    ) -> Option<(usize, ActiveFork, ModifierCombination)> {
        self.keymap.with_forks(|forks| {
            if forks.is_empty() {
                return None;
            }
            let held = self.held_modifiers();
            let mut state = StateBits {
                modifiers: held,
                leds: LedIndicator::from_bits(LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed)),
                mouse: MouseButtons::from_bits(self.mouse.buttons),
            };
            let layer = 1u32.checked_shl(self.keymap.pressed_layer(source).into()).unwrap_or(0);
            let mut used = [false; MAX_FORKS];
            let mut first = None;
            let mut replacement = trigger;
            let mut keep = self.fork_keep_mask;
            let mut suppress = ModifierCombination::default();
            'chain: loop {
                for (i, fork) in forks.iter().enumerate() {
                    if used[i]
                        || self.fork_states[i].is_some()
                        || fork.trigger != replacement
                        || fork.layers != u32::MAX && fork.layers & layer == 0
                    {
                        continue;
                    }
                    let matches = (fork.match_any & state) != StateBits::default()
                        && (fork.match_none & state) == StateBits::default();
                    if !matches && fork.negative_output == KeyAction::Transparent {
                        continue;
                    }
                    replacement = if matches {
                        fork.positive_output
                    } else {
                        fork.negative_output
                    };
                    first.get_or_insert(i);
                    let hidden = fork.match_any.modifiers & !fork.kept_modifiers;
                    suppress |= hidden;
                    keep = (keep & !fork.match_any.modifiers) | fork.kept_modifiers;
                    if !fork.bindable {
                        break 'chain;
                    }
                    used[i] = true;
                    state.modifiers &= !hidden;
                    continue 'chain;
                }
                break;
            }
            let index = first?;
            let active = ActiveFork {
                replacement,
                suppress,
                source,
                hidden: held & suppress & !keep,
            };
            Some((index, active, keep))
        })
    }

    pub(super) fn activate_fork(&mut self, (index, active, keep): (usize, ActiveFork, ModifierCombination)) -> bool {
        self.fork_keep_mask = keep;
        self.fork_states[index] = Some(active);
        // macOS needs the modifier release before the replacement key.
        let readded = match active.replacement {
            KeyAction::Single(Action::KeyWithModifier(_, mods)) => mods,
            _ => ModifierCombination::default(),
        };
        (active.hidden & !readded).into_bits() != 0
    }

    pub(super) fn fork_reads_mouse_button(&self, key: HidKeyCode) -> bool {
        if !key.is_mouse_button() {
            return false;
        }
        let button = MouseButtons::from_bits(1 << (key as u8 - HidKeyCode::MouseBtn1 as u8));
        self.keymap.with_forks(|forks| {
            forks
                .iter()
                .any(|f| ((f.match_any.mouse | f.match_none.mouse) & button).into_bits() != 0)
        })
    }

    pub(super) fn suppressed_modifiers(&self) -> ModifierCombination {
        let mask = self
            .fork_states
            .iter()
            .flatten()
            .fold(ModifierCombination::default(), |m, f| m | f.suppress);
        mask & !self.fork_keep_mask
    }

    /// Clear the active fork on release; returns true when suppressed modifiers were restored.
    pub(super) fn finish_fork(&mut self, source: KeyboardEventSource) -> bool {
        let Some(index) = self
            .fork_states
            .iter()
            .position(|f| f.is_some_and(|f| f.source == source))
        else {
            return false;
        };
        let before = self.resolve_modifiers(false);
        self.fork_states[index] = None;
        self.resolve_modifiers(false) != before
    }
}
