//! Auto mouse layer
//!
//! Subscribes to [`PointingEvent`]s coming from pointing devices (e.g. PMW3610)
//! and activates a configured layer whenever cursor motion (X/Y axis) is
//! detected.
//!
//! Multiple entries can be configured to give each pointing device its own
//! target_layer/threshold/timeout. For each event the entry whose `device_id` matches
//! the event's `device_id` is selected first; otherwise the entry with
//! `device_id == None` (if any) is used as a fallback. Events that match
//! neither are ignored.
//!
//! The `deactivate_on_key` / `reset_timeout_on_key` options are
//! driven by [`ActionEvent`]s, published when a key action resolves. Tap-hold,
//! morse, and tap dance keys are therefore classified by their final result;
//! see [`keypress_step`] for the actions that cannot be classified.

use embassy_futures::select::{Either, Either3, select, select3};
use embassy_time::{Duration, Instant, Timer};
use heapless::Vec;
use rmk_macro::processor;
use rmk_types::action::Action;
use rmk_types::keycode::{HidKeyCode, KeyCode};

use crate::MAX_AUTO_MOUSE_LAYERS;
use crate::config::AutoMouseLayerConfig;
use crate::core_traits::{Processor, Runnable};
use crate::event::{
    ActionEvent, Axis, AxisValType, EventSubscriber, LayerChangeEvent, PointingEvent, SubscribableEvent,
};
use crate::keymap::KeyMap;

/// [`Runnable`] for the auto mouse layer task.
///
/// Always subscribes to [`PointingEvent`] and [`LayerChangeEvent`]; additionally subscribes
/// to [`ActionEvent`] only when an entry sets `deactivate_on_key` or `reset_timeout_on_key`,
/// so `[event.action].subs` (default `0`) only needs to be raised to `1` when opting into those options.
/// If those options are set while `[event.action].subs` resolves to `0`, startup panics; raise
/// it via a `keyboard.toml` pointed to by `KEYBOARD_TOML_PATH`.
/// Construct with [`AutoMouseLayerRunner::new`] and pass to `run_all!`. If the keymap has no
/// auto mouse layer configured (or every entry's layer is out of range), [`Runnable::run`] parks
/// forever on [`core::future::pending`] so it can sit alongside the other tasks without doing anything.
#[processor(subscribe = [PointingEvent, LayerChangeEvent])]
#[::rmk::macros::runnable_generated]
pub struct AutoMouseLayerRunner<'a, 'k> {
    keymap: &'k KeyMap<'a>,
    /// Active hold deadline per entry (`Some` means this entry holds `target_layer`).
    deadlines: [Option<Instant>; MAX_AUTO_MOUSE_LAYERS],
    /// Whether overlap with a manually-activated layer has already been warned per entry.
    overlap_warned: [bool; MAX_AUTO_MOUSE_LAYERS],
    /// `true` if any valid entry has `deactivate_on_key` or `reset_timeout_on_key` set.
    any_action_event_configured: bool,
    has_valid_entries: bool,
}

impl<'a, 'k> AutoMouseLayerRunner<'a, 'k> {
    pub fn new(keymap: &'k KeyMap<'a>) -> Self {
        let num_layer = keymap.num_layer();
        let (has_valid_entries, any_action_event_configured) = keymap.with_auto_mouse_layers(|configs| {
            let mut has_valid = false;
            let mut any_action = false;
            for config in configs {
                if (config.target_layer as usize) >= num_layer {
                    warn!(
                        "auto_mouse_layer: configured target_layer {} is out of range (keymap has {} layers); \
                         entry for device_id {:?} will be ignored",
                        config.target_layer, num_layer, config.device_id
                    );
                    continue;
                }
                has_valid = true;
                any_action |= config.deactivate_on_key || config.reset_timeout_on_key;
            }
            (has_valid, any_action)
        });
        Self {
            keymap,
            deadlines: [None; MAX_AUTO_MOUSE_LAYERS],
            overlap_warned: [false; MAX_AUTO_MOUSE_LAYERS],
            any_action_event_configured,
            has_valid_entries,
        }
    }

    async fn on_pointing_event(&mut self, event: PointingEvent) {
        let num_layer = self.keymap.num_layer();
        let Some((idx, target_layer)) = self.keymap.with_auto_mouse_layers(|configs| {
            let idx = match_entry(configs, num_layer, event.device_id)?;
            // threshold == 0 would short-circuit motion detection — guard against
            // a misconfigured Rust-API caller bypassing AutoMouseLayerConfig::new.
            if !is_cursor_motion(&event, configs[idx].threshold.max(1)) {
                return None;
            }
            Some((idx, configs[idx].target_layer))
        }) else {
            return;
        };
        let activated_by_us = self.keymap.activate_layer_if_inactive(target_layer);
        let outcome = self.keymap.with_auto_mouse_layers(|configs| {
            pointing_step(
                configs,
                &mut self.deadlines,
                &mut self.overlap_warned,
                idx,
                Instant::now(),
                activated_by_us,
            )
        });
        if outcome == PointingOutcome::OverlapFirstSeen {
            warn!(
                "auto_mouse_layer: layer {} is already active when motion was detected; \
                 the layer is likely driven by another key (MO/TG). The auto mouse layer \
                 will not be deactivated on timeout while overlap holds.",
                target_layer
            );
        }
    }

    async fn on_layer_change_event(&mut self, LayerChangeEvent(top): LayerChangeEvent) {
        // Layer turned off externally (MO/TG key etc.) — release our hold.
        let keymap = self.keymap;
        keymap.with_auto_mouse_layers(|configs| {
            for (i, cfg) in configs.iter().enumerate() {
                if self.deadlines[i].is_some() && !keymap.is_layer_active(cfg.target_layer) {
                    self.deadlines[i] = None;
                    trace!(
                        "auto_mouse_layer: cleared tracking for layer {} (top now {})",
                        cfg.target_layer, top
                    );
                }
            }
        });
    }

    async fn on_action_event(&mut self, event: ActionEvent) {
        if !event.keyboard_event.pressed || !self.any_action_event_configured {
            return;
        }
        if !self.deadlines.iter().any(Option::is_some) {
            return;
        }
        let keymap = self.keymap;
        let released = keymap.with_auto_mouse_layers(|configs| {
            keypress_step(
                configs,
                &mut self.deadlines,
                &mut self.overlap_warned,
                event.action,
                Instant::now(),
                |idx, action| keymap.matches_auto_mouse_deactivate_except(idx, action, event.keyboard_event.source),
            )
        });
        for layer in released {
            self.keymap.deactivate_layer_if_active(layer);
        }
    }

    async fn on_deadline(&mut self) {
        let released = self
            .keymap
            .with_auto_mouse_layers(|configs| timeout_step(configs, &mut self.deadlines, Instant::now()));
        for layer in released {
            self.keymap.deactivate_layer_if_active(layer);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PointingOutcome {
    Holding,
    OverlapFirstSeen,
    Idle,
}

impl Runnable for AutoMouseLayerRunner<'_, '_> {
    async fn run(&mut self) -> ! {
        if !self.has_valid_entries {
            core::future::pending().await
        }
        let mut sub = <Self as Processor>::subscriber();
        assert!(
            !self.any_action_event_configured || crate::ACTION_EVENT_SUB_SIZE != 0,
            "auto_mouse_layer: deactivate_on_key / reset_timeout_on_key need `[event.action] subs = 1`"
        );
        let mut action_sub = self.any_action_event_configured.then(ActionEvent::subscriber);
        loop {
            let action_fut = async {
                match action_sub.as_mut() {
                    Some(action_sub) => action_sub.next_event().await,
                    None => core::future::pending().await,
                }
            };
            match self.deadlines.iter().copied().flatten().min() {
                Some(deadline) => match select3(Timer::at(deadline), sub.next_event(), action_fut).await {
                    Either3::First(_) => self.on_deadline().await,
                    Either3::Second(event) => self.process(event).await,
                    Either3::Third(event) => self.on_action_event(event).await,
                },
                None => match select(sub.next_event(), action_fut).await {
                    Either::First(event) => self.process(event).await,
                    Either::Second(event) => self.on_action_event(event).await,
                },
            }
        }
    }
}

/// Find the valid entry that should handle an event from `device_id`.
///
/// Exact `device_id` match wins; otherwise the first valid entry with
/// `device_id == None` is used as a fallback.
fn match_entry(configs: &[AutoMouseLayerConfig], num_layer: usize, device_id: u8) -> Option<usize> {
    let valid = |c: &AutoMouseLayerConfig| (c.target_layer as usize) < num_layer;
    if let Some(i) = configs.iter().position(|c| valid(c) && c.device_id == Some(device_id)) {
        return Some(i);
    }
    configs.iter().position(|c| valid(c) && c.device_id.is_none())
}

fn layer_still_held(configs: &[AutoMouseLayerConfig], deadlines: &[Option<Instant>], layer: u8) -> bool {
    configs
        .iter()
        .zip(deadlines)
        .any(|(c, d)| d.is_some() && c.target_layer == layer)
}

/// Whether some entry other than `idx` currently holds `layer`.
fn layer_shared_with_other(
    configs: &[AutoMouseLayerConfig],
    deadlines: &[Option<Instant>],
    idx: usize,
    layer: u8,
) -> bool {
    configs
        .iter()
        .zip(deadlines)
        .enumerate()
        .any(|(i, (c, d))| i != idx && d.is_some() && c.target_layer == layer)
}

fn timeout_step(
    configs: &[AutoMouseLayerConfig],
    deadlines: &mut [Option<Instant>],
    now: Instant,
) -> Vec<u8, MAX_AUTO_MOUSE_LAYERS> {
    let mut released: Vec<u8, MAX_AUTO_MOUSE_LAYERS> = Vec::new();
    for i in 0..configs.len() {
        if !deadlines[i].is_some_and(|d| d <= now) {
            continue;
        }
        deadlines[i] = None;
        let layer = configs[i].target_layer;
        if !layer_still_held(configs, deadlines, layer) {
            let _ = released.push(layer);
        }
    }
    released
}

fn pointing_step(
    configs: &[AutoMouseLayerConfig],
    deadlines: &mut [Option<Instant>],
    overlap_warned: &mut [bool],
    idx: usize,
    now: Instant,
    activated_by_us: bool,
) -> PointingOutcome {
    let target_layer = configs[idx].target_layer;
    let shared_with_other = layer_shared_with_other(configs, deadlines, idx, target_layer);
    if activated_by_us || shared_with_other {
        overlap_warned[idx] = false;
        deadlines[idx] = Some(now + configs[idx].timeout);
        PointingOutcome::Holding
    } else if deadlines[idx].is_some() {
        deadlines[idx] = Some(now + configs[idx].timeout);
        PointingOutcome::Idle
    } else if !overlap_warned[idx] {
        overlap_warned[idx] = true;
        PointingOutcome::OverlapFirstSeen
    } else {
        PointingOutcome::Idle
    }
}

/// Handle a key press for opt-in entries: release entries whose layer should deactivate,
/// or extend the deadline for entries opted into `reset_timeout_on_key`. Returns the
/// layers that no sibling still holds after this step.
///
/// Actions that emit no single keycode/modifier set (layer switches, macros,
/// `Again`/`Repeat`, `GraveEscape`, ...) are unclassifiable and never deactivate;
/// the timeout path clears the layer instead.
fn keypress_step(
    configs: &[AutoMouseLayerConfig],
    deadlines: &mut [Option<Instant>],
    overlap_warned: &mut [bool],
    action: Action,
    now: Instant,
    mut matches_deactivate_except: impl FnMut(usize, Action) -> bool,
) -> Vec<u8, MAX_AUTO_MOUSE_LAYERS> {
    let mut released: Vec<u8, MAX_AUTO_MOUSE_LAYERS> = Vec::new();
    let classifiable = match action {
        Action::Key(KeyCode::Hid(HidKeyCode::Again)) => false,
        Action::Key(_) | Action::KeyWithModifier(_, _) | Action::OneShotKey(_) => true,
        Action::Modifier(mods) => mods.into_bits() != 0,
        _ => false,
    };
    let mut is_deactivate_except = |idx: usize| -> bool {
        if matches_deactivate_except(idx, action) {
            return true;
        }
        // For `KeyWithModifier(hid, _)` / `OneShotKey(hid)`, also check the underlying keycode
        // (so e.g. Shift+MouseBtn1 stays covered by `BuiltinKeyGroup::MOUSE`).
        if let Action::KeyWithModifier(hid, _) | Action::OneShotKey(hid) = action {
            return matches_deactivate_except(idx, Action::Key(KeyCode::Hid(hid)));
        }
        false
    };

    for i in 0..configs.len() {
        if deadlines[i].is_none() {
            continue;
        }
        let cfg = &configs[i];
        let causes_deactivation = cfg.deactivate_on_key && classifiable && !is_deactivate_except(i);
        if causes_deactivation {
            deadlines[i] = None;
            overlap_warned[i] = false;
            let layer = cfg.target_layer;
            if !layer_still_held(configs, deadlines, layer) {
                let _ = released.push(layer);
            }
        } else if cfg.reset_timeout_on_key {
            extend_deadline(&mut deadlines[i], now, cfg.timeout);
        }
    }
    released
}

/// Push `deadline` forward to `now + timeout` if it would extend, not shorten, the current deadline.
fn extend_deadline(deadline: &mut Option<Instant>, now: Instant, timeout: Duration) {
    let new_deadline = now + timeout;
    match *deadline {
        Some(current) if current >= new_deadline => {}
        _ => *deadline = Some(new_deadline),
    }
}

/// Only relative X/Y axis deltas count as cursor motion. Scroll-only events
/// (Z/H/V) do not activate the layer.
///
/// Absolute-position axes ([`AxisValType::Abs`], e.g. analogue joysticks) are
/// also ignored here: their `value` reports the current position rather than a
/// delta, so a stick held off-centre would keep the layer pinned on forever.
/// Absolute pointing devices need to be converted to relative deltas upstream.
fn is_cursor_motion(event: &PointingEvent, threshold: u16) -> bool {
    event.axes.iter().any(|axis| {
        matches!(axis.typ, AxisValType::Rel)
            && matches!(axis.axis, Axis::X | Axis::Y)
            && axis.value.unsigned_abs() >= threshold
    })
}

#[cfg(test)]
mod tests {
    use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
    use rmk_types::key_position::{Hand, KeyPos};
    use rmk_types::modifier::ModifierCombination;

    use super::*;
    use crate::event::{AxisEvent, AxisValType};

    const NUM_LAYERS: usize = 8;

    fn axis(axis: Axis, value: i16) -> AxisEvent {
        AxisEvent {
            typ: AxisValType::Rel,
            axis,
            value,
        }
    }

    fn abs_axis(axis: Axis, value: i16) -> AxisEvent {
        AxisEvent {
            typ: AxisValType::Abs,
            axis,
            value,
        }
    }

    fn event(axes: [AxisEvent; 3]) -> PointingEvent {
        PointingEvent { device_id: 0, axes }
    }

    fn at(millis: u64) -> Instant {
        Instant::from_millis(millis)
    }

    fn cfg(device_id: Option<u8>, target_layer: u8) -> AutoMouseLayerConfig {
        AutoMouseLayerConfig {
            device_id,
            target_layer,
            timeout: Duration::from_millis(100),
            threshold: 1,
            deactivate_on_key: false,
            deactivate_except: KeyGroup::mouse(),
            reset_timeout_on_key: false,
        }
    }

    fn deactivate_cfg(target_layer: u8, deactivate_except: &'static KeyGroup) -> AutoMouseLayerConfig {
        AutoMouseLayerConfig {
            deactivate_on_key: true,
            deactivate_except,
            ..cfg(Some(1), target_layer)
        }
    }

    fn extend_cfg(target_layer: u8, timeout_ms: u64) -> AutoMouseLayerConfig {
        AutoMouseLayerConfig {
            timeout: Duration::from_millis(timeout_ms),
            reset_timeout_on_key: true,
            ..cfg(Some(1), target_layer)
        }
    }

    fn step_key(
        configs: &[AutoMouseLayerConfig],
        deadlines: &mut [Option<Instant>],
        action: Action,
        pos: Option<KeyPos>,
        hand: Hand,
        now: Instant,
    ) -> Vec<u8, MAX_AUTO_MOUSE_LAYERS> {
        let mut warned = [false; MAX_AUTO_MOUSE_LAYERS];
        keypress_step(configs, deadlines, &mut warned, action, now, |idx, a| {
            configs[idx].deactivate_except.matches(a, pos, hand)
        })
    }

    #[test]
    fn is_cursor_motion_detects_x_or_y() {
        let zero = axis(Axis::Z, 0);
        assert!(is_cursor_motion(&event([axis(Axis::X, 5), zero, zero]), 1));
        assert!(is_cursor_motion(&event([zero, axis(Axis::Y, -3), zero]), 1));
    }

    #[test]
    fn is_cursor_motion_ignores_scroll_axes() {
        let zero = axis(Axis::X, 0);
        assert!(!is_cursor_motion(&event([zero, zero, axis(Axis::Z, 100)]), 1));
        assert!(!is_cursor_motion(&event([zero, zero, axis(Axis::V, 100)]), 1));
        assert!(!is_cursor_motion(&event([zero, zero, axis(Axis::H, 100)]), 1));
    }

    #[test]
    fn is_cursor_motion_applies_threshold() {
        let zero = axis(Axis::Y, 0);
        assert!(!is_cursor_motion(&event([axis(Axis::X, 2), zero, zero]), 3));
        assert!(is_cursor_motion(&event([axis(Axis::X, 3), zero, zero]), 3));
    }

    #[test]
    fn is_cursor_motion_detects_when_both_x_and_y_present() {
        let zero_z = axis(Axis::Z, 0);
        assert!(is_cursor_motion(
            &event([axis(Axis::X, 4), axis(Axis::Y, 7), zero_z]),
            3
        ));
        assert!(is_cursor_motion(
            &event([axis(Axis::X, 1), axis(Axis::Y, 5), zero_z]),
            3
        ));
        assert!(!is_cursor_motion(
            &event([axis(Axis::X, 2), axis(Axis::Y, 2), zero_z]),
            3
        ));
    }

    #[test]
    fn is_cursor_motion_ignores_absolute_component_when_mixed_with_relative() {
        let zero_z = axis(Axis::Z, 0);
        assert!(!is_cursor_motion(
            &event([abs_axis(Axis::X, i16::MAX), axis(Axis::Y, 1), zero_z]),
            3
        ));
        assert!(is_cursor_motion(
            &event([abs_axis(Axis::X, i16::MAX), axis(Axis::Y, 5), zero_z]),
            3
        ));
    }

    #[test]
    fn is_cursor_motion_ignores_absolute_axes() {
        let zero = axis(Axis::Y, 0);
        assert!(!is_cursor_motion(&event([abs_axis(Axis::X, i16::MAX), zero, zero]), 1));
        assert!(!is_cursor_motion(&event([zero, abs_axis(Axis::Y, -32000), zero]), 1));
    }

    #[test]
    fn match_entry_prefers_exact_device_id() {
        let configs = [cfg(None, 0), cfg(Some(1), 0), cfg(Some(2), 0)];
        assert_eq!(match_entry(&configs, NUM_LAYERS, 1), Some(1));
        assert_eq!(match_entry(&configs, NUM_LAYERS, 2), Some(2));
    }

    #[test]
    fn match_entry_falls_back_to_no_device_id() {
        let configs = [cfg(Some(1), 0), cfg(None, 0), cfg(Some(2), 0)];
        assert_eq!(match_entry(&configs, NUM_LAYERS, 7), Some(1));
    }

    #[test]
    fn match_entry_returns_none_when_no_match_and_no_fallback() {
        let configs = [cfg(Some(1), 0), cfg(Some(2), 0)];
        assert_eq!(match_entry(&configs, NUM_LAYERS, 7), None);
    }

    #[test]
    fn match_entry_skips_out_of_range_target_layer() {
        let configs = [cfg(Some(1), 9), cfg(None, 2)];
        assert_eq!(match_entry(&configs, 4, 1), Some(1));
    }

    #[test]
    fn layer_still_held_and_shared_checks() {
        let configs = [cfg(Some(1), 2), cfg(Some(2), 2)];
        assert!(layer_still_held(&configs, &[Some(at(100)), None], 2));
        assert!(!layer_still_held(&configs, &[None, None], 2));
        assert!(layer_shared_with_other(&configs, &[Some(at(100)), Some(at(200))], 0, 2));
        assert!(!layer_shared_with_other(&configs, &[Some(at(100)), None], 0, 2));
    }

    #[test]
    fn timeout_step_releases_layer_when_last_holder_expires() {
        let configs = [cfg(Some(1), 3)];
        let mut deadlines = [Some(at(100))];

        let released = timeout_step(&configs, &mut deadlines, at(150));

        assert_eq!(released.as_slice(), &[3]);
        assert!(deadlines[0].is_none());
    }

    #[test]
    fn timeout_step_keeps_shared_layer_alive_while_a_sibling_still_holds_it() {
        let configs = [cfg(Some(1), 2), cfg(Some(2), 2)];
        let mut deadlines = [Some(at(50)), Some(at(500))];

        let released = timeout_step(&configs, &mut deadlines, at(100));

        assert!(released.is_empty());
        assert!(deadlines[0].is_none());
        assert_eq!(deadlines[1], Some(at(500)));
    }

    #[test]
    fn timeout_step_releases_shared_layer_when_all_holders_expire_simultaneously() {
        let configs = [cfg(Some(1), 4), cfg(Some(2), 4)];
        let mut deadlines = [Some(at(50)), Some(at(80))];

        let released = timeout_step(&configs, &mut deadlines, at(100));

        assert_eq!(released.as_slice(), &[4]);
        assert!(deadlines[0].is_none());
        assert!(deadlines[1].is_none());
    }

    #[test]
    fn timeout_step_releases_multiple_distinct_layers_that_expire_together() {
        let configs = [cfg(Some(1), 3), cfg(Some(2), 5)];
        let mut deadlines = [Some(at(100)), Some(at(150))];

        let released = timeout_step(&configs, &mut deadlines, at(200));

        assert_eq!(released.len(), 2);
        assert!(released.contains(&3));
        assert!(released.contains(&5));
        assert!(deadlines[0].is_none());
        assert!(deadlines[1].is_none());
    }

    #[test]
    fn timeout_step_expires_entry_when_deadline_equals_now() {
        let configs = [cfg(Some(1), 3)];
        let mut deadlines = [Some(at(100))];

        let released = timeout_step(&configs, &mut deadlines, at(100));

        assert_eq!(released.as_slice(), &[3]);
        assert!(deadlines[0].is_none());
    }

    #[test]
    fn pointing_step_holds_layer_when_activation_succeeds() {
        let configs = [cfg(Some(1), 2)];
        let mut deadlines = [None];
        let mut warned = [false];

        let outcome = pointing_step(&configs, &mut deadlines, &mut warned, 0, at(1000), true);

        assert_eq!(outcome, PointingOutcome::Holding);
        assert_eq!(deadlines[0], Some(at(1000) + configs[0].timeout));
        assert!(!warned[0]);
    }

    #[test]
    fn pointing_step_piggybacks_on_a_sibling_that_already_holds_the_shared_layer() {
        let configs = [cfg(Some(1), 2), cfg(Some(2), 2)];
        let mut deadlines = [Some(at(500)), None];
        let mut warned = [false; 2];

        let outcome = pointing_step(&configs, &mut deadlines, &mut warned, 1, at(1000), false);

        assert_eq!(outcome, PointingOutcome::Holding);
        assert_eq!(deadlines[1], Some(at(1000) + configs[1].timeout));
        assert_eq!(deadlines[0], Some(at(500)));
    }

    #[test]
    fn pointing_step_warns_once_and_resets_when_we_regain_hold() {
        let configs = [cfg(Some(1), 2)];
        let mut deadlines = [None];
        let mut warned = [false];

        assert_eq!(
            pointing_step(&configs, &mut deadlines, &mut warned, 0, at(1000), false),
            PointingOutcome::OverlapFirstSeen
        );
        assert!(deadlines[0].is_none());
        assert!(warned[0]);

        assert_eq!(
            pointing_step(&configs, &mut deadlines, &mut warned, 0, at(1100), false),
            PointingOutcome::Idle
        );

        assert_eq!(
            pointing_step(&configs, &mut deadlines, &mut warned, 0, at(1200), true),
            PointingOutcome::Holding
        );
        assert!(!warned[0]);
        assert_eq!(deadlines[0], Some(at(1200) + configs[0].timeout));
    }

    #[test]
    fn pointing_step_extends_deadline_on_repeated_motion_from_holding_entry() {
        let configs = [cfg(Some(1), 3)];
        let mut deadlines = [Some(at(200))];
        let mut warned = [false];

        let outcome = pointing_step(&configs, &mut deadlines, &mut warned, 0, at(1000), false);

        assert_eq!(outcome, PointingOutcome::Idle);
        assert_eq!(deadlines[0], Some(at(1000) + configs[0].timeout));
    }

    // ── deactivate_on_key / deactivate_except ─────────────────────────────

    static LCTRL_GROUP: KeyGroup = KeyGroup::from_array(
        BuiltinKeyGroup::MOUSE,
        [KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)))],
    );
    static LCTRL_LSHIFT_GROUP: KeyGroup = KeyGroup::from_array(
        BuiltinKeyGroup::MOUSE,
        [
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
            KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LShift))),
        ],
    );

    #[test]
    fn keypress_step_releases_layer_when_non_mouse_key_pressed() {
        let non_mouse_keys = [
            HidKeyCode::A,
            HidKeyCode::Z,
            HidKeyCode::Kc0,
            HidKeyCode::Space,
            HidKeyCode::Enter,
            HidKeyCode::Escape,
            HidKeyCode::Semicolon,
        ];
        let configs = [deactivate_cfg(3, KeyGroup::mouse())];
        for hid in non_mouse_keys {
            let mut deadlines = [Some(at(1000))];
            let released = step_key(
                &configs,
                &mut deadlines,
                Action::Key(KeyCode::Hid(hid)),
                None,
                Hand::Unknown,
                at(2000),
            );
            assert_eq!(released.as_slice(), &[3], "key {:?} should release layer", hid);
            assert!(deadlines[0].is_none());
        }
    }

    #[test]
    fn keypress_step_keeps_layer_active_for_all_mouse_key_variants() {
        let mouse_keys = [
            HidKeyCode::MouseUp,
            HidKeyCode::MouseDown,
            HidKeyCode::MouseLeft,
            HidKeyCode::MouseRight,
            HidKeyCode::MouseBtn1,
            HidKeyCode::MouseBtn2,
            HidKeyCode::MouseBtn3,
            HidKeyCode::MouseBtn4,
            HidKeyCode::MouseBtn5,
            HidKeyCode::MouseBtn6,
            HidKeyCode::MouseBtn7,
            HidKeyCode::MouseBtn8,
            HidKeyCode::MouseWheelUp,
            HidKeyCode::MouseWheelDown,
            HidKeyCode::MouseWheelLeft,
            HidKeyCode::MouseWheelRight,
            HidKeyCode::MouseAccel0,
            HidKeyCode::MouseAccel1,
            HidKeyCode::MouseAccel2,
        ];
        let configs = [deactivate_cfg(3, KeyGroup::mouse())];
        for hid in mouse_keys {
            assert!(hid.is_mouse_key());
            let mut deadlines = [Some(at(1000))];
            let released = step_key(
                &configs,
                &mut deadlines,
                Action::Key(KeyCode::Hid(hid)),
                None,
                Hand::Unknown,
                at(2000),
            );
            assert!(released.is_empty(), "mouse key {:?} unexpectedly released", hid);
            assert!(deadlines[0].is_some());
        }
    }

    #[test]
    fn keypress_step_empty_deactivate_except_releases_on_mouse_key() {
        let configs = [deactivate_cfg(3, KeyGroup::empty())];
        let mut deadlines = [Some(at(1000))];
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(deadlines[0].is_none());
    }

    #[test]
    fn keypress_step_keeps_layer_active_for_exception_key() {
        let configs = [deactivate_cfg(3, &LCTRL_GROUP)];
        let mut deadlines = [Some(at(1000))];

        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
            None,
            Hand::Unknown,
            at(2000),
        );

        assert!(released.is_empty());
        assert_eq!(deadlines[0], Some(at(1000)));
    }

    #[test]
    fn keypress_step_releases_layer_for_consumer_and_system_control_keys() {
        use rmk_types::keycode::{ConsumerKey, SystemControlKey};
        let configs = [deactivate_cfg(3, KeyGroup::empty())];
        for kc in [
            KeyCode::Consumer(ConsumerKey::VolumeIncrement),
            KeyCode::Consumer(ConsumerKey::PlayPause),
            KeyCode::SystemControl(SystemControlKey::Sleep),
        ] {
            let mut deadlines = [Some(at(1000))];
            let released = step_key(&configs, &mut deadlines, Action::Key(kc), None, Hand::Unknown, at(2000));
            assert_eq!(released.as_slice(), &[3]);
            assert!(deadlines[0].is_none());
        }
    }

    #[test]
    fn keypress_step_handles_shared_and_mixed_entries() {
        let mut c1 = deactivate_cfg(4, &LCTRL_GROUP);
        c1.device_id = Some(2);
        let configs = [deactivate_cfg(4, KeyGroup::empty()), c1];
        let mut deadlines = [Some(at(1000)), Some(at(1000))];

        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
            None,
            Hand::Unknown,
            at(2000),
        );

        assert!(released.is_empty());
        assert!(deadlines[0].is_none());
        assert!(deadlines[1].is_some());
    }

    #[test]
    fn keypress_step_keeps_layer_active_for_unclassifiable_actions() {
        use rmk_types::keycode::SpecialKey;
        let configs = [deactivate_cfg(3, KeyGroup::empty())];
        for action in [
            Action::LayerOn(2),
            Action::TriggerMacro(0),
            Action::OneShotModifier(ModifierCombination::LCTRL),
            Action::Key(KeyCode::Hid(HidKeyCode::Again)),
            Action::Special(SpecialKey::Repeat),
            Action::Special(SpecialKey::GraveEscape),
            Action::Modifier(ModifierCombination::new()),
        ] {
            let mut deadlines = [Some(at(1000))];
            let released = step_key(&configs, &mut deadlines, action, None, Hand::Unknown, at(2000));
            assert!(released.is_empty(), "{:?} should not release layer", action);
            assert!(deadlines[0].is_some());
        }
    }

    #[test]
    fn keypress_step_modifier_coverage_rules() {
        // Fully covered by LCtrl + LShift -> stays active
        let configs = [deactivate_cfg(3, &LCTRL_LSHIFT_GROUP)];
        let mut deadlines = [Some(at(1000))];
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Modifier(ModifierCombination::LCTRL | ModifierCombination::LSHIFT),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert_eq!(deadlines[0], Some(at(1000)));

        // Partially covered (only LCtrl) -> releases
        let configs = [deactivate_cfg(3, &LCTRL_GROUP)];
        let mut deadlines = [Some(at(1000))];
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Modifier(ModifierCombination::LCTRL | ModifierCombination::LSHIFT),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(deadlines[0].is_none());

        // Side mismatch (RCtrl vs LCtrl) -> releases
        let mut deadlines = [Some(at(1000))];
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Modifier(ModifierCombination::RCTRL),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(deadlines[0].is_none());
    }

    #[test]
    fn keypress_step_supports_hand_and_pos_in_deactivate_except() {
        static GROUP: KeyGroup = KeyGroup::from_array(
            BuiltinKeyGroup::LEFT_HAND,
            [KeyGroupItem::Pos(KeyPos { row: 3, col: 2 })],
        );
        let configs = [deactivate_cfg(3, &GROUP)];
        let mut deadlines = [Some(at(1000))];

        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            Some(KeyPos { row: 1, col: 0 }),
            Hand::Left,
            at(2000),
        );
        assert!(released.is_empty());
        assert!(deadlines[0].is_some());

        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::Space)),
            Some(KeyPos { row: 3, col: 2 }),
            Hand::Right,
            at(2000),
        );
        assert!(released.is_empty());
        assert!(deadlines[0].is_some());

        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::J)),
            Some(KeyPos { row: 1, col: 7 }),
            Hand::Right,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(deadlines[0].is_none());
    }

    // ── reset_timeout_on_key ─────────────────────────────────────────────

    #[test]
    fn keypress_step_extends_deadline_when_not_deactivating() {
        let mut c = deactivate_cfg(3, &LCTRL_GROUP);
        c.reset_timeout_on_key = true;
        c.timeout = Duration::from_millis(500);
        let configs = [c];
        let mut deadlines = [Some(at(1000))];

        // Exception key extends deadline
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert_eq!(deadlines[0], Some(at(2500)));

        // Non-exception key deactivates and clears deadline
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            None,
            Hand::Unknown,
            at(2100),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(deadlines[0].is_none());
    }

    #[test]
    fn keypress_step_does_not_shorten_deadline_and_ignores_inactive_entries() {
        let configs = [extend_cfg(3, 100)];
        let mut deadlines = [Some(at(10_000))];
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert_eq!(deadlines[0], Some(at(10_000)));

        // Inactive entry stays inactive
        let mut deadlines = [None];
        let released = step_key(
            &configs,
            &mut deadlines,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert!(deadlines[0].is_none());
    }
}
