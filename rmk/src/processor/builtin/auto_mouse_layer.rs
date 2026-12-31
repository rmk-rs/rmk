//! Auto mouse layer processor
//!
//! Subscribes to [`PointingEvent`]s coming from pointing devices (e.g. PMW3610)
//! and publishes [`KeyboardEvent::temp_layer`] to activate a configured layer
//! whenever cursor motion (X/Y axis) is detected.
//!
//! Multiple entries can be configured to give each pointing device its own
//! `target_layer`/`threshold`/`timeout`. For each event the entry whose `device_id`
//! matches the event's `device_id` is selected first; otherwise the entry with
//! `device_id == None` (if any) is used as a fallback. Events that match neither
//! are ignored.
//!
//! The `deactivate_on_key` / `reset_timeout_on_key` options are driven by
//! [`ActionEvent`]s, published when a key action resolves. Tap-hold, morse, and
//! tap dance keys are therefore classified by their final result; see
//! [`keypress_step`] for the actions that cannot be classified.

use embassy_time::Instant;
use heapless::Vec;
use rmk_macro::processor;
use rmk_types::action::Action;
use rmk_types::keycode::KeyCode;

use crate::MAX_AUTO_MOUSE_LAYERS;
use crate::config::AutoMouseLayerConfig;
use crate::core_traits::DeadlineProcessor;
use crate::event::{ActionEvent, Axis, AxisValType, KeyboardEvent, PointingEvent, publish_event};
use crate::keymap::KeyMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveHold {
    layer: u8,
    deadline: Instant,
}

/// [`DeadlineProcessor`] for the auto mouse layer feature.
///
/// Subscribes to [`PointingEvent`] and [`ActionEvent`], and publishes
/// [`KeyboardEvent::temp_layer`] to hold and release the configured layer.
#[processor(subscribe = [PointingEvent, ActionEvent], deadline)]
pub struct AutoMouseLayerProcessor<'a, 'k> {
    keymap: &'k KeyMap<'a>,
    /// Active `(layer, deadline)` per entry, recording the actual activated layer.
    active: [Option<ActiveHold>; MAX_AUTO_MOUSE_LAYERS],
}

impl<'a, 'k> AutoMouseLayerProcessor<'a, 'k> {
    pub fn new(keymap: &'k KeyMap<'a>) -> Self {
        let num_layer = keymap.num_layer();
        keymap.with_auto_mouse_layers(|configs| {
            for config in configs {
                if (config.target_layer as usize) >= num_layer {
                    warn!(
                        "auto_mouse_layer: configured target_layer {} is out of range (keymap has {} layers); \
                         entry for device_id {:?} will be ignored",
                        config.target_layer, num_layer, config.device_id
                    );
                }
            }
        });
        Self {
            keymap,
            active: [None; MAX_AUTO_MOUSE_LAYERS],
        }
    }

    async fn on_pointing_event(&mut self, event: PointingEvent) {
        let num_layer = self.keymap.num_layer();
        let Some((idx, target_layer, timeout)) = self.keymap.with_auto_mouse_layers(|configs| {
            let idx = match_entry(configs, num_layer, event.device_id)?;
            // threshold == 0 would short-circuit motion detection — guard against
            // a misconfigured Rust-API caller bypassing AutoMouseLayerConfig::new.
            if !is_cursor_motion(&event, configs[idx].threshold.max(1)) {
                return None;
            }
            Some((idx, configs[idx].target_layer, configs[idx].timeout))
        }) else {
            return;
        };

        let (release_old, newly_held) = pointing_step(&mut self.active, idx, target_layer, Instant::now() + timeout);
        if let Some(old_layer) = release_old {
            publish_event(KeyboardEvent::temp_layer(old_layer, false));
        }
        // Re-emit activation if the layer was turned off externally (e.g. `TG`) before our deadline expired.
        if newly_held || !self.keymap.is_layer_active(target_layer) {
            publish_event(KeyboardEvent::temp_layer(target_layer, true));
        }
    }

    async fn on_action_event(&mut self, event: ActionEvent) {
        if !event.keyboard_event.pressed || !self.active.iter().any(Option::is_some) {
            return;
        }
        let keymap = self.keymap;
        let released = keymap.with_auto_mouse_layers(|configs| {
            keypress_step(
                configs,
                &mut self.active,
                event.action,
                Instant::now(),
                |idx, action| keymap.matches_auto_mouse_deactivate_except(idx, action, event.keyboard_event.source),
            )
        });
        for layer in released {
            publish_event(KeyboardEvent::temp_layer(layer, false));
        }
    }
}

impl DeadlineProcessor for AutoMouseLayerProcessor<'_, '_> {
    fn deadline(&self) -> Option<Instant> {
        self.active.iter().filter_map(|h| h.map(|h| h.deadline)).min()
    }

    async fn on_deadline(&mut self) {
        for layer in timeout_step(&mut self.active, Instant::now()) {
            publish_event(KeyboardEvent::temp_layer(layer, false));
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

fn is_layer_held(active: &[Option<ActiveHold>], layer: u8) -> bool {
    active.iter().flatten().any(|h| h.layer == layer)
}

/// Record a motion hold for `idx` on `layer` until `deadline`.
///
/// Returns `(release_old, newly_held)`:
/// - `release_old`: the previously held layer if `idx` switched layers and no sibling still holds it.
/// - `newly_held`: `true` if `layer`'s holder count transitioned `0 -> 1`.
fn pointing_step(active: &mut [Option<ActiveHold>], idx: usize, layer: u8, deadline: Instant) -> (Option<u8>, bool) {
    let old_layer = active[idx].map(|h| h.layer);
    let was_held = is_layer_held(active, layer);
    active[idx] = Some(ActiveHold { layer, deadline });
    let release_old = old_layer.filter(|&old| old != layer && !is_layer_held(active, old));
    (release_old, !was_held)
}

/// Expire entries whose deadline has elapsed and return layers whose holder count dropped `1 -> 0`.
fn timeout_step(active: &mut [Option<ActiveHold>], now: Instant) -> Vec<u8, MAX_AUTO_MOUSE_LAYERS> {
    let mut released: Vec<u8, MAX_AUTO_MOUSE_LAYERS> = Vec::new();
    for i in 0..active.len() {
        let Some(hold) = active[i] else {
            continue;
        };
        if hold.deadline > now {
            continue;
        }
        active[i] = None;
        if !is_layer_held(active, hold.layer) {
            let _ = released.push(hold.layer);
        }
    }
    released
}

/// Handle a key press for opt-in entries: release entries whose layer should deactivate,
/// or extend the deadline for entries opted into `reset_timeout_on_key`. Returns the
/// layers whose holder count dropped `1 -> 0` in this step.
///
/// Actions that emit no single keycode/modifier set (layer switches, macro triggers,
/// user keys, keyboard controls, ...) are unclassifiable and never deactivate; resolved
/// actions (including `SK`/`OSM`, `Again`/`Repeat`, `GraveEscape`) are classified directly.
fn keypress_step(
    configs: &[AutoMouseLayerConfig],
    active: &mut [Option<ActiveHold>],
    action: Action,
    now: Instant,
    mut matches_deactivate_except: impl FnMut(usize, Action) -> bool,
) -> Vec<u8, MAX_AUTO_MOUSE_LAYERS> {
    let mut released: Vec<u8, MAX_AUTO_MOUSE_LAYERS> = Vec::new();
    let classifiable = matches!(
        action,
        Action::Key(_) | Action::KeyWithModifier(_, _) | Action::Modifier(_)
    );
    let mut is_deactivate_except = |idx: usize| -> bool {
        if matches_deactivate_except(idx, action) {
            return true;
        }
        // For `KeyWithModifier(hid, _)`, also check the underlying keycode
        // (so e.g. Shift+MouseBtn1 stays covered by `BuiltinKeyGroup::MOUSE`).
        if let Action::KeyWithModifier(hid, _) = action {
            return matches_deactivate_except(idx, Action::Key(KeyCode::Hid(hid)));
        }
        false
    };

    for i in 0..configs.len() {
        let Some(hold) = active[i] else {
            continue;
        };
        let cfg = &configs[i];
        let causes_deactivation = cfg.deactivate_on_key && classifiable && !is_deactivate_except(i);
        if causes_deactivation {
            active[i] = None;
            if !is_layer_held(active, hold.layer) {
                let _ = released.push(hold.layer);
            }
        } else if cfg.reset_timeout_on_key {
            let new_deadline = now + cfg.timeout;
            if hold.deadline < new_deadline {
                active[i] = Some(ActiveHold {
                    deadline: new_deadline,
                    ..hold
                });
            }
        }
    }
    released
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
    use embassy_time::Duration;
    use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
    use rmk_types::key_position::{Hand, KeyPos};
    use rmk_types::keycode::HidKeyCode;
    use rmk_types::modifier::ModifierCombination;

    use super::*;
    use crate::event::{AxisEvent, AxisValType, SubscribableEvent};
    use crate::keyboard::Keyboard;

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

    fn hold(layer: u8, millis: u64) -> Option<ActiveHold> {
        Some(ActiveHold {
            layer,
            deadline: at(millis),
        })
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
        active: &mut [Option<ActiveHold>],
        action: Action,
        pos: Option<KeyPos>,
        hand: Hand,
        now: Instant,
    ) -> Vec<u8, MAX_AUTO_MOUSE_LAYERS> {
        keypress_step(configs, active, action, now, |idx, a| {
            configs[idx].deactivate_except.matches(Some(a), pos, hand)
        })
    }

    async fn drain_keyboard_events(
        keyboard: &mut Keyboard<'_>,
        sub: &mut <KeyboardEvent as SubscribableEvent>::Subscriber,
    ) {
        while let Some(ev) = sub.try_next_message_pure() {
            keyboard.process_inner(ev).await;
        }
    }

    /// The mouse layer counts as a layer turning on, so motion ends a waiting `layer_enter` sticky.
    #[test]
    fn motion_ends_layer_enter_stickies_only() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::KeymapData;
        use crate::test_support::test_block_on;

        for layer_enter in [false, true] {
            test_block_on(async {
                let sticky = KeyAction::Sticky(
                    Action::Modifier(ModifierCombination::LCTRL),
                    rmk_types::sticky::STICKY_PROFILE_DEFAULT,
                );
                let mut data = KeymapData::<1, 1, 2>::new([[[sticky]], [[KeyAction::Transparent]]]);
                let mut behavior = BehaviorConfig::default();
                behavior.sticky_key.default_profile.release_on.layer_enter = layer_enter;
                behavior
                    .auto_mouse_layer
                    .push(AutoMouseLayerConfig::new(None, 1, Duration::from_millis(500), 1))
                    .unwrap();
                let positional = PositionalConfig::<1, 1>::default();
                let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
                let mut keyboard = Keyboard::new(&keymap);
                let mut sub = KeyboardEvent::subscriber();
                while sub.try_next_message_pure().is_some() {}
                let mut processor = AutoMouseLayerProcessor::new(&keymap);

                keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
                keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
                assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::LCTRL);

                processor.on_pointing_event(PointingEvent::relative_xy(0, 5, 0)).await;
                drain_keyboard_events(&mut keyboard, &mut sub).await;
                assert!(keymap.is_layer_active(1));
                let held = keyboard.resolve_modifiers(false) == ModifierCombination::LCTRL;
                assert_eq!(held, !layer_enter);
            });
        }
    }

    #[test]
    fn is_cursor_motion_detects_x_or_y() {
        assert!(is_cursor_motion(&PointingEvent::relative_xy(0, 5, 0), 1));
        assert!(is_cursor_motion(&PointingEvent::relative_xy(0, 0, -3), 1));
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
        assert!(!is_cursor_motion(&PointingEvent::relative_xy(0, 2, 0), 3));
        assert!(is_cursor_motion(&PointingEvent::relative_xy(0, 3, 0), 3));
    }

    #[test]
    fn is_cursor_motion_detects_when_both_x_and_y_present() {
        assert!(is_cursor_motion(&PointingEvent::relative_xy(0, 4, 7), 3));
        assert!(is_cursor_motion(&PointingEvent::relative_xy(0, 1, 5), 3));
        assert!(!is_cursor_motion(&PointingEvent::relative_xy(0, 2, 2), 3));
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
    fn timeout_step_releases_expired_layers() {
        let mut active = [hold(3, 100), hold(5, 500)];

        let released = timeout_step(&mut active, at(150));

        assert_eq!(released.as_slice(), &[3]);
        assert!(active[0].is_none());
        assert_eq!(active[1], hold(5, 500));
    }

    #[test]
    fn timeout_step_releases_multiple_entries_that_expire_together() {
        let mut active = [hold(3, 100), hold(5, 150)];

        let released = timeout_step(&mut active, at(200));

        assert_eq!(released.as_slice(), &[3, 5]);
        assert!(active[0].is_none());
        assert!(active[1].is_none());
    }

    #[test]
    fn timeout_step_expires_entry_when_deadline_equals_now() {
        let mut active = [hold(3, 100)];

        let released = timeout_step(&mut active, at(100));

        assert_eq!(released.as_slice(), &[3]);
        assert!(active[0].is_none());
    }

    #[test]
    fn pointing_step_tracks_refcounts_and_layer_switches() {
        let mut active = [None, None];

        // 0 -> 1 activates layer 2.
        assert_eq!(pointing_step(&mut active, 0, 2, at(100)), (None, true));
        assert_eq!(active[0], hold(2, 100));

        // Extending same entry keeps count at 1.
        assert_eq!(pointing_step(&mut active, 0, 2, at(150)), (None, false));
        assert_eq!(active[0], hold(2, 150));

        // Sibling joining layer 2 keeps count at 2 without re-activating.
        assert_eq!(pointing_step(&mut active, 1, 2, at(200)), (None, false));
        assert_eq!(active[1], hold(2, 200));

        // Entry 0 switches to layer 3: layer 2 is still held by entry 1, layer 3 activates.
        assert_eq!(pointing_step(&mut active, 0, 3, at(250)), (None, true));
        assert_eq!(active[0], hold(3, 250));

        // Entry 1 switches to layer 3: layer 2 drops 1 -> 0, layer 3 is already held by entry 0.
        assert_eq!(pointing_step(&mut active, 1, 3, at(300)), (Some(2), false));
        assert_eq!(active[1], hold(3, 300));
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
            let mut active = [hold(3, 1000)];
            let released = step_key(
                &configs,
                &mut active,
                Action::Key(KeyCode::Hid(hid)),
                None,
                Hand::Unknown,
                at(2000),
            );
            assert_eq!(released.as_slice(), &[3], "key {:?} should release layer", hid);
            assert!(active[0].is_none());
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
            let mut active = [hold(3, 1000)];
            let released = step_key(
                &configs,
                &mut active,
                Action::Key(KeyCode::Hid(hid)),
                None,
                Hand::Unknown,
                at(2000),
            );
            assert!(released.is_empty(), "mouse key {:?} unexpectedly released", hid);
            assert!(active[0].is_some());
        }
    }

    #[test]
    fn keypress_step_empty_deactivate_except_releases_on_mouse_key() {
        let configs = [deactivate_cfg(3, KeyGroup::empty())];
        let mut active = [hold(3, 1000)];
        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(active[0].is_none());
    }

    #[test]
    fn keypress_step_keeps_layer_active_for_exception_key() {
        let configs = [deactivate_cfg(3, &LCTRL_GROUP)];
        let mut active = [hold(3, 1000)];

        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
            None,
            Hand::Unknown,
            at(2000),
        );

        assert!(released.is_empty());
        assert_eq!(active[0], hold(3, 1000));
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
            let mut active = [hold(3, 1000)];
            let released = step_key(&configs, &mut active, Action::Key(kc), None, Hand::Unknown, at(2000));
            assert_eq!(released.as_slice(), &[3]);
            assert!(active[0].is_none());
        }
    }

    #[test]
    fn keypress_step_handles_shared_and_mixed_entries() {
        let mut c1 = deactivate_cfg(4, &LCTRL_GROUP);
        c1.device_id = Some(2);
        let configs = [deactivate_cfg(4, KeyGroup::empty()), c1];
        let mut active = [hold(4, 1000), hold(4, 1000)];

        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
            None,
            Hand::Unknown,
            at(2000),
        );

        assert!(released.is_empty());
        assert!(active[0].is_none());
        assert!(active[1].is_some());
    }

    #[test]
    fn keypress_step_keeps_layer_active_for_unclassifiable_actions() {
        use rmk_types::keycode::SpecialKey;
        let configs = [deactivate_cfg(3, KeyGroup::empty())];
        for action in [
            Action::No,
            Action::LayerOn(2),
            Action::TriggerMacro(0),
            Action::Special(SpecialKey::Repeat),
            Action::Special(SpecialKey::GraveEscape),
        ] {
            let mut active = [hold(3, 1000)];
            let released = step_key(&configs, &mut active, action, None, Hand::Unknown, at(2000));
            assert!(released.is_empty(), "{:?} should not release layer", action);
            assert!(active[0].is_some());
        }
    }

    #[test]
    fn keypress_step_modifier_coverage_rules() {
        // Fully covered by LCtrl + LShift -> stays active
        let configs = [deactivate_cfg(3, &LCTRL_LSHIFT_GROUP)];
        let mut active = [hold(3, 1000)];
        let released = step_key(
            &configs,
            &mut active,
            Action::Modifier(ModifierCombination::LCTRL | ModifierCombination::LSHIFT),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert_eq!(active[0], hold(3, 1000));

        // Partially covered (only LCtrl) -> releases
        let configs = [deactivate_cfg(3, &LCTRL_GROUP)];
        let mut active = [hold(3, 1000)];
        let released = step_key(
            &configs,
            &mut active,
            Action::Modifier(ModifierCombination::LCTRL | ModifierCombination::LSHIFT),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(active[0].is_none());

        // Side mismatch (RCtrl vs LCtrl) -> releases
        let mut active = [hold(3, 1000)];
        let released = step_key(
            &configs,
            &mut active,
            Action::Modifier(ModifierCombination::RCTRL),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(active[0].is_none());
    }

    #[test]
    fn keypress_step_supports_hand_and_pos_in_deactivate_except() {
        static GROUP: KeyGroup = KeyGroup::from_array(
            BuiltinKeyGroup::LEFT_HAND,
            [KeyGroupItem::Pos(KeyPos { row: 3, col: 2 })],
        );
        let configs = [deactivate_cfg(3, &GROUP)];
        let mut active = [hold(3, 1000)];

        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            Some(KeyPos { row: 1, col: 0 }),
            Hand::Left,
            at(2000),
        );
        assert!(released.is_empty());
        assert!(active[0].is_some());

        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::Space)),
            Some(KeyPos { row: 3, col: 2 }),
            Hand::Right,
            at(2000),
        );
        assert!(released.is_empty());
        assert!(active[0].is_some());

        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::J)),
            Some(KeyPos { row: 1, col: 7 }),
            Hand::Right,
            at(2000),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(active[0].is_none());
    }

    // ── reset_timeout_on_key ─────────────────────────────────────────────

    #[test]
    fn keypress_step_extends_deadline_when_not_deactivating() {
        let mut c = deactivate_cfg(3, &LCTRL_GROUP);
        c.reset_timeout_on_key = true;
        c.timeout = Duration::from_millis(500);
        let configs = [c];
        let mut active = [hold(3, 1000)];

        // Exception key extends deadline
        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert_eq!(active[0], hold(3, 2500));

        // Non-exception key deactivates and clears hold
        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            None,
            Hand::Unknown,
            at(2100),
        );
        assert_eq!(released.as_slice(), &[3]);
        assert!(active[0].is_none());
    }

    #[test]
    fn keypress_step_does_not_shorten_deadline_and_ignores_inactive_entries() {
        let configs = [extend_cfg(3, 100)];
        let mut active = [hold(3, 10_000)];
        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert_eq!(active[0], hold(3, 10_000));

        // Inactive entry stays inactive
        let mut active = [None];
        let released = step_key(
            &configs,
            &mut active,
            Action::Key(KeyCode::Hid(HidKeyCode::A)),
            None,
            Hand::Unknown,
            at(2000),
        );
        assert!(released.is_empty());
        assert!(active[0].is_none());
    }

    #[test]
    fn external_deactivation_under_higher_layer_clears_auto_mouse_hold() {
        use embassy_time::MockDriver;
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};
        use crate::test_support::test_block_on;

        test_block_on(async {
            let mut data = KeymapData::<1, 1, 3>::new([[[KeyAction::No]], [[KeyAction::No]], [[KeyAction::No]]]);
            let mut behavior = BehaviorConfig::default();
            behavior
                .auto_mouse_layer
                .push(AutoMouseLayerConfig::new(None, 1, Duration::from_millis(500), 1))
                .unwrap();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            let mut sub = KeyboardEvent::subscriber();
            while sub.try_next_message_pure().is_some() {}
            let mut processor = AutoMouseLayerProcessor::new(&keymap);

            let motion = PointingEvent::relative_xy(0, 5, 0);

            // Keep layer 2 active above target layer 1 so top layer stays 2 throughout.
            keymap.activate_layer(2);
            processor.on_pointing_event(motion).await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(keymap.is_layer_active(1));

            // Motion after an external toggle-off reactivates layer 1 even before the old deadline expires.
            keymap.toggle_layer(1);
            assert!(!keymap.is_layer_active(1));
            processor.on_pointing_event(motion).await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(keymap.is_layer_active(1));

            // Externally toggle layer 1 off then manually back on while layer 2 stays top.
            keymap.toggle_layer(1);
            assert!(!keymap.is_layer_active(1));
            keymap.toggle_layer(1);
            assert!(keymap.is_layer_active(1));

            // Timeout must not deactivate the manually re-enabled layer 1.
            MockDriver::get().advance(Duration::from_millis(600));
            processor.on_deadline().await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(keymap.is_layer_active(1));
            assert!(keymap.is_layer_active(2));
        });
    }

    #[test]
    fn shared_target_layer_stays_active_until_all_holding_entries_expire() {
        use embassy_time::MockDriver;
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};
        use crate::test_support::test_block_on;

        test_block_on(async {
            let mut data = KeymapData::<1, 1, 3>::new([[[KeyAction::No]], [[KeyAction::No]], [[KeyAction::No]]]);
            let mut behavior = BehaviorConfig::default();
            behavior
                .auto_mouse_layer
                .push(AutoMouseLayerConfig::new(Some(1), 2, Duration::from_millis(100), 1))
                .unwrap();
            behavior
                .auto_mouse_layer
                .push(AutoMouseLayerConfig::new(Some(2), 2, Duration::from_millis(300), 1))
                .unwrap();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            let mut sub = KeyboardEvent::subscriber();
            while sub.try_next_message_pure().is_some() {}
            let mut processor = AutoMouseLayerProcessor::new(&keymap);

            processor.on_pointing_event(PointingEvent::relative_xy(1, 5, 0)).await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(keymap.is_layer_active(2));

            // Sibling entry joins the shared hold without re-emitting activation.
            processor.on_pointing_event(PointingEvent::relative_xy(2, 5, 0)).await;
            assert_eq!(sub.try_next_message_pure(), None);
            assert!(processor.active[1].is_some());

            // First entry expires; layer 2 stays active while entry 1 still holds it.
            MockDriver::get().advance(Duration::from_millis(150));
            processor.on_deadline().await;
            assert_eq!(sub.try_next_message_pure(), None);
            assert!(keymap.is_layer_active(2));
            assert!(processor.active[0].is_none());
            assert!(processor.active[1].is_some());

            // Second entry expires; layer 2 turns off.
            MockDriver::get().advance(Duration::from_millis(200));
            processor.on_deadline().await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(!keymap.is_layer_active(2));
            assert!(processor.active[1].is_none());
        });
    }

    #[cfg(feature = "host")]
    #[test]
    fn runtime_target_layer_change_releases_actual_activated_layer() {
        use embassy_time::MockDriver;
        use rmk_types::action::KeyAction;

        use crate::config::behavior::AutoMouseLayer;
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};
        use crate::test_support::test_block_on;

        test_block_on(async {
            let mut data = KeymapData::<1, 1, 4>::new([
                [[KeyAction::No]],
                [[KeyAction::No]],
                [[KeyAction::No]],
                [[KeyAction::No]],
            ]);
            let mut behavior = BehaviorConfig::default();
            behavior
                .auto_mouse_layer
                .push(AutoMouseLayerConfig::new(None, 1, Duration::from_millis(200), 1))
                .unwrap();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            let mut sub = KeyboardEvent::subscriber();
            while sub.try_next_message_pure().is_some() {}
            let mut processor = AutoMouseLayerProcessor::new(&keymap);

            let motion = PointingEvent::relative_xy(0, 5, 0);

            // Activate layer 1, then retarget config to layer 2 before timeout.
            processor.on_pointing_event(motion).await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(keymap.is_layer_active(1));

            let mut updated = keymap.get_auto_mouse_layer(0).unwrap();
            updated.target_layer = 2;
            assert!(keymap.set_auto_mouse_layer(0, &updated));
            assert!(keymap.is_layer_active(1));

            // New motion switches cleanly from old layer 1 to new layer 2.
            processor.on_pointing_event(motion).await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(!keymap.is_layer_active(1));
            assert!(keymap.is_layer_active(2));

            // Retarget to layer 3 and let deadline expire without further motion -> releases layer 2.
            let updated2 = AutoMouseLayer {
                target_layer: 3,
                ..updated
            };
            assert!(keymap.set_auto_mouse_layer(0, &updated2));
            MockDriver::get().advance(Duration::from_millis(250));
            processor.on_deadline().await;
            drain_keyboard_events(&mut keyboard, &mut sub).await;
            assert!(!keymap.is_layer_active(2));
            assert!(!keymap.is_layer_active(3));
        });
    }
}
