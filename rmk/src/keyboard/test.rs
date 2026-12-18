use embassy_time::Duration;
use rmk_types::action::{KeyAction, TouchAction, TouchGesture};
use rmk_types::fork::Fork;
use rmk_types::key_position::KeyPos;
use rmk_types::modifier::ModifierCombination;
use rmk_types::morse::{MorseMode, MorseProfile};

use super::*;
use crate::config::{BehaviorConfig, ForksConfig, PositionalConfig};
use crate::event::{KeyboardEvent, KeyboardEventSource, TouchPos};
use crate::test_support::test_block_on as block_on;
use crate::{a, k, layer, mo, osl, th, thp};

#[rustfmt::skip]
pub const fn get_keymap() -> [[[KeyAction; 14]; 5]; 2] {
    [
        layer!([
            [k!(Grave), k!(Kc1), k!(Kc2), k!(Kc3), k!(Kc4), k!(Kc5), k!(Kc6), k!(Kc7), k!(Kc8), k!(Kc9), k!(Kc0), k!(Minus), k!(Equal), k!(Backspace)],
            [k!(Tab), k!(Q), k!(W), k!(E), k!(R), k!(T), k!(Y), k!(U), k!(I), k!(O), k!(P), k!(LeftBracket), k!(RightBracket), k!(Backslash)],
            [k!(Escape), thp!(A, LShift, 0), th!(S, LGui), k!(D), k!(F), k!(G), k!(H), k!(J), k!(K), k!(L), k!(Semicolon), k!(Quote), a!(No), k!(Enter)],
            [k!(LShift), k!(Z), k!(X), k!(C), k!(V), k!(B), k!(N), k!(M), k!(Comma), k!(Dot), k!(Slash), a!(No), a!(No), k!(RShift)],
            [k!(LCtrl), k!(LGui), k!(LAlt), a!(No), a!(No), k!(Space), a!(No), a!(No), a!(No), mo!(1), k!(RAlt), a!(No), k!(RGui), k!(RCtrl)]
        ]),
        layer!([
            [k!(Grave), k!(F1), k!(F2), k!(F3), k!(F4), k!(F5), k!(F6), k!(F7), k!(F8), k!(F9), k!(F10), k!(F11), k!(F12), k!(Delete)],
            [a!(No), a!(Transparent), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No)],
            [k!(CapsLock), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No)],
            [a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), k!(Up)],
            [a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), k!(Left), a!(No), k!(Down), k!(Right)]
        ]),
    ]
}

fn create_test_keyboard_with_config(mut config: BehaviorConfig) -> Keyboard<'static> {
    // `get_keymap`'s tap-hold at (row 2, col 1) references profile index 0.
    // Populate it unless the caller supplied its own table.
    if config.morse.profiles.is_empty() {
        let _ = config.morse.profiles.push(MorseProfile::new(
            Some(true),
            Some(MorseMode::PermissiveHold),
            None,
            None,
        ));
    }
    // Box::leak is acceptable in tests: nextest runs each #[test] in its own process,
    // so the leaked memory is reclaimed when the process exits.
    let behavior_config: &'static mut BehaviorConfig = Box::leak(Box::new(config));
    let per_key_config: &'static PositionalConfig<5, 14> = Box::leak(Box::new(PositionalConfig::default()));
    let data = Box::leak(Box::new(crate::keymap::KeymapData::new(get_keymap())));
    let keymap = block_on(KeyMap::new(data, behavior_config, per_key_config));
    let keymap_ref = Box::leak(Box::new(keymap));

    Keyboard::new(keymap_ref)
}

fn create_test_keyboard() -> Keyboard<'static> {
    create_test_keyboard_with_config(BehaviorConfig::default())
}

/// The clear key must not snapshot the selected profile: a queued profile action makes that
/// snapshot stale. It sends a clear that names no profile instead, resolved when the BLE task
/// applies it.
#[cfg(feature = "_ble")]
#[test]
fn clear_profile_key_defers_the_target_to_the_ble_task() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

    let mut keyboard = create_test_keyboard();
    crate::state::update_status(|status| status.selected = 0);
    BLE_PROFILE_CHANNEL.clear();
    // A profile switch is still queued when the clear key is tapped.
    BLE_PROFILE_CHANNEL.try_send(BleProfileAction::Switch(1)).unwrap();
    let (_, actions) = block_on(embassy_futures::join::join(
        keyboard.process_user(crate::NUM_BLE_PROFILES as u8 + 2, KeyboardEvent::key(0, 0, false)),
        async {
            let switched = BLE_PROFILE_CHANNEL.receive().await;
            // The BLE task applies the queued switch before the clear action lands.
            crate::state::update_status(|status| status.selected = 1);
            (switched, BLE_PROFILE_CHANNEL.receive().await)
        },
    ));
    assert!(matches!(
        actions,
        (BleProfileAction::Switch(1), BleProfileAction::ClearBond(None))
    ));
}

#[cfg(feature = "_ble")]
#[test]
fn early_tap_hold_and_direct_input_notify_pending_battery_updates() {
    block_on(async {
        let mut behavior = BehaviorConfig::default();
        behavior.morse.enable_flow_tap = true;
        let mut keyboard = create_test_keyboard_with_config(behavior);
        keyboard.last_press_time = Instant::now();
        let mut last_key = LAST_KEY_TIMESTAMP.receiver().unwrap();
        // Flow-tap resolves before inner action execution, just like direct HID input.
        for event in [
            KeyboardEvent::key(2, 2, true),
            KeyboardEvent::keycode(HidKeyCode::Right, true),
        ] {
            last_key.try_get();
            keyboard.process_inner(event).await;
            assert!(
                last_key.try_changed().is_some(),
                "battery activity missing for {event:?}"
            );
            keyboard
                .process_inner(KeyboardEvent {
                    pressed: false,
                    ..event
                })
                .await;
        }
    });
}

#[cfg(feature = "_ble")]
#[test]
fn tap_hold_alone_notifies_pending_battery_updates() {
    block_on(async {
        let mut behavior = BehaviorConfig::default();
        behavior.morse.default_profile = MorseProfile::new(Some(false), Some(MorseMode::Normal), Some(200), None);
        let mut keyboard = create_test_keyboard_with_config(behavior);
        let mut last_key = LAST_KEY_TIMESTAMP.receiver().unwrap();
        for pressed in [true, false] {
            last_key.try_get();
            keyboard.process_inner(KeyboardEvent::key(2, 2, pressed)).await;
            assert!(
                last_key.try_changed().is_some(),
                "battery update still waiting after tap-hold input"
            );
        }
    });
}

#[test]
fn every_sticky_shape_set_handles_only_its_own_shapes() {
    async fn check<const MODIFIER: bool, const LAYER: bool, const TAP_KEY: bool>() {
        for (action, enabled) in [
            (Action::Modifier(ModifierCombination::LSHIFT), MODIFIER),
            (Action::LayerOn(1), LAYER),
            (
                Action::KeyWithModifier(HidKeyCode::Tab, ModifierCombination::LALT),
                TAP_KEY,
            ),
        ] {
            let keymap = create_test_keyboard().keymap;
            let mut keyboard = Keyboard::<MODIFIER, LAYER, TAP_KEY>::new_with_sticky_shapes(keymap);
            for pressed in [true, false] {
                keyboard
                    .process_action_sticky_key(action, u8::MAX, KeyboardEvent::key(0, 0, pressed), Instant::now())
                    .await;
            }
            assert_eq!(keyboard.sticky_key_state.deadline().is_some(), enabled, "{action:?}");
        }
    }

    block_on(async {
        check::<false, false, false>().await;
        check::<false, false, true>().await;
        check::<false, true, false>().await;
        check::<false, true, true>().await;
        check::<true, false, false>().await;
        check::<true, false, true>().await;
        check::<true, true, false>().await;
        check::<true, true, true>().await;
    });
}

#[test]
fn sticky_layer_keyup_observes_hold_threshold_without_timeout_poll() {
    let main = async {
        let mut config = BehaviorConfig::default();
        config.sticky_key.default_profile.timeout = Duration::from_secs(1);
        config.sticky_key.default_profile.release_after_hold =
            crate::config::StickyKeyHoldDuration::from_duration(Duration::from_millis(100));
        let mut keyboard = create_test_keyboard_with_config(config);
        keyboard
            .keymap
            .set_action_at(KeyboardEventSource::Key(KeyPos { row: 0, col: 0 }), 0, osl!(1));

        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert!(keyboard.keymap.is_layer_active(1));

        // Model an event-first wakeup: time has elapsed, but the keyboard
        // loop has not processed the sticky timeout before this key-up.
        embassy_time::MockDriver::get().advance(Duration::from_millis(150));
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;

        assert!(!keyboard.keymap.is_layer_active(1));
    };
    block_on(main);
}

#[test]
fn host_written_one_shot_layer_observes_hold_threshold_like_sticky() {
    let main = async {
        let mut config = BehaviorConfig::default();
        config.sticky_key.default_profile.timeout = Duration::from_secs(1);
        config.sticky_key.default_profile.release_after_hold =
            crate::config::StickyKeyHoldDuration::from_duration(Duration::from_millis(100));
        let mut keyboard = create_test_keyboard_with_config(config);
        keyboard.keymap.set_action_at(
            KeyboardEventSource::Key(KeyPos { row: 0, col: 0 }),
            0,
            KeyAction::Single(Action::OneShotLayer(1)),
        );

        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert!(keyboard.keymap.is_layer_active(1));

        embassy_time::MockDriver::get().advance(Duration::from_millis(150));
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;

        assert!(!keyboard.keymap.is_layer_active(1));
    };
    block_on(main);
}

#[test]
fn buffered_one_shot_layer_uses_the_original_press_time() {
    let main = async {
        let mut config = BehaviorConfig::default();
        config.sticky_key.default_profile.release_after_hold =
            crate::config::StickyKeyHoldDuration::from_duration(Duration::from_millis(100));
        let mut keyboard = create_test_keyboard_with_config(config);
        let action = KeyAction::Single(Action::OneShotLayer(1));

        // The key was pressed 150 ms before it is processed, as when it waited in the buffer.
        let press_time = Instant::now();
        embassy_time::MockDriver::get().advance(Duration::from_millis(150));
        keyboard
            .process_key_action(&action, KeyboardEvent::combo(3, true), press_time)
            .await;
        assert!(keyboard.keymap.is_layer_active(1));

        keyboard
            .process_key_action(&action, KeyboardEvent::combo(3, false), Instant::now())
            .await;
        assert!(!keyboard.keymap.is_layer_active(1));
    };
    block_on(main);
}

#[test]
fn buffered_physical_one_shot_layer_uses_the_original_press_time() {
    let main = async {
        let mut config = BehaviorConfig::default();
        config.sticky_key.default_profile.release_after_hold =
            crate::config::StickyKeyHoldDuration::from_duration(Duration::from_millis(100));
        let mut keyboard = create_test_keyboard_with_config(config);
        let action = KeyAction::Single(Action::OneShotLayer(1));
        keyboard
            .keymap
            .set_action_at(KeyboardEventSource::Key(KeyPos { row: 0, col: 0 }), 0, action);

        // Buffered behind an unresolved key for 150 ms, then fired.
        keyboard.held_buffer.push(HeldKey::new(
            KeyboardEvent::key(0, 0, true),
            action,
            KeyState::Pressed(MorsePattern::default()),
            Instant::now(),
            Instant::now(),
        ));
        embassy_time::MockDriver::get().advance(Duration::from_millis(150));
        keyboard.fire_held_non_morse_keys().await;
        assert!(keyboard.keymap.is_layer_active(1));

        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert!(!keyboard.keymap.is_layer_active(1));
    };
    block_on(main);
}

#[test]
fn buffered_combo_sticky_layer_keeps_action_and_release_identity() {
    let main = async {
        let mut config = BehaviorConfig::default();
        config.sticky_key.default_profile.release_after_hold =
            crate::config::StickyKeyHoldDuration::from_duration(Duration::from_millis(0));
        let mut keyboard = create_test_keyboard_with_config(config);
        let action = osl!(1);

        keyboard.held_buffer.push(HeldKey::new(
            KeyboardEvent::combo(3, true),
            action,
            KeyState::Pressed(MorsePattern::default()),
            Instant::now(),
            Instant::now(),
        ));
        keyboard.fire_held_non_morse_keys().await;
        assert!(keyboard.keymap.is_layer_active(1));

        keyboard
            .process_key_action(&action, KeyboardEvent::combo(3, false), Instant::now())
            .await;
        assert!(!keyboard.keymap.is_layer_active(1));
    };
    block_on(main);
}

#[test]
fn buffered_combo_sticky_tap_key_keeps_action_and_release_identity() {
    let main = async {
        let mut config = BehaviorConfig::default();
        config.sticky_key.default_profile.release_after_hold =
            crate::config::StickyKeyHoldDuration::from_duration(Duration::from_millis(0));
        let mut keyboard = create_test_keyboard_with_config(config);
        let action = KeyAction::Sticky(Action::KeyWithModifier(HidKeyCode::Tab, ModifierCombination::LALT), 0);

        keyboard.held_buffer.push(HeldKey::new(
            KeyboardEvent::combo(4, true),
            action,
            KeyState::Pressed(MorsePattern::default()),
            Instant::now(),
            Instant::now(),
        ));
        keyboard.fire_held_non_morse_keys().await;
        assert!(keyboard.held_keycodes().contains(&HidKeyCode::Tab));

        keyboard
            .process_key_action(&action, KeyboardEvent::combo(4, false), Instant::now())
            .await;
        assert!(!keyboard.held_keycodes().contains(&HidKeyCode::Tab));
    };
    block_on(main);
}

async fn force_timeout_first_hold(keyboard: &mut Keyboard<'static>) {
    let key = keyboard.next_buffered_key().unwrap();
    embassy_time::Timer::at(key.timeout_time).await;
    keyboard.fire_buffered_key_timeout(key).await;
}

fn create_test_keyboard_with_forks(fork1: Fork, fork2: Fork) -> Keyboard<'static> {
    let mut cfg = ForksConfig::default();
    let _ = cfg.forks.push(fork1);
    let _ = cfg.forks.push(fork2);
    create_test_keyboard_with_config(BehaviorConfig {
        fork: cfg,
        ..BehaviorConfig::default()
    })
}

/// A test keyboard with one touchpad, whose actions per layer come from `touch_map`.
fn create_test_keyboard_with_touch(touch_map: [[TouchAction; 1]; 2]) -> Keyboard<'static> {
    let mut config = BehaviorConfig::default();
    // `get_keymap`'s tap-hold at (row 2, col 1) references profile index 0.
    let _ = config.morse.profiles.push(MorseProfile::new(
        Some(true),
        Some(MorseMode::PermissiveHold),
        None,
        None,
    ));
    let behavior_config: &'static mut BehaviorConfig = Box::leak(Box::new(config));
    let per_key_config: &'static PositionalConfig<5, 14> = Box::leak(Box::new(PositionalConfig::default()));
    let data = Box::leak(Box::new(
        crate::keymap::KeymapData::new(get_keymap()).with_touch(touch_map),
    ));
    let keymap = Box::leak(Box::new(block_on(KeyMap::new(data, behavior_config, per_key_config))));
    Keyboard::new(keymap)
}

/// A press or release of touchpad 0's tap.
fn tap(pressed: bool) -> KeyboardEvent {
    KeyboardEvent {
        pressed,
        source: KeyboardEventSource::Touch(TouchPos {
            id: 0,
            gesture: TouchGesture::Tap,
        }),
    }
}

#[test]
fn touch_gesture_runs_its_action_on_the_active_layer() {
    let main = async {
        let mut keyboard = create_test_keyboard_with_touch([
            [TouchAction::new().with(TouchGesture::Tap, k!(B))],
            [TouchAction::new().with(TouchGesture::Tap, k!(C))],
        ]);

        keyboard.process_inner(tap(true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::B);
        keyboard.process_inner(tap(false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // A tap started on layer 0 releases its layer 0 action after layer 1 turns on.
        keyboard.process_inner(tap(true)).await;
        keyboard.process_inner(KeyboardEvent::key(4, 9, true)).await;
        keyboard.process_inner(tap(false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // With layer 1 on, the tap runs layer 1's action.
        keyboard.process_inner(tap(true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::C);
        keyboard.process_inner(tap(false)).await;
        keyboard.process_inner(KeyboardEvent::key(4, 9, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
    };
    block_on(main);
}

#[test]
fn a_transparent_touch_gesture_takes_the_action_below() {
    let main = async {
        let mut keyboard = create_test_keyboard_with_touch([
            [TouchAction::new().with(TouchGesture::Tap, k!(B))],
            [TouchAction::transparent()],
        ]);

        keyboard.process_inner(KeyboardEvent::key(4, 9, true)).await;
        keyboard.process_inner(tap(true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::B);
        keyboard.process_inner(tap(false)).await;
        keyboard.process_inner(KeyboardEvent::key(4, 9, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
    };
    block_on(main);
}

#[test]
fn direct_keycodes_bypass_keymap_combos_and_forks() {
    block_on(async {
        let mut behavior = BehaviorConfig::default();
        behavior.combo.combos[0] = Some(Combo::new(combo::ComboConfig::new(
            [k!(Right), k!(Up)],
            k!(Escape),
            None,
        )));
        behavior
            .fork
            .forks
            .push(Fork {
                trigger: k!(Right),
                positive_output: k!(B),
                negative_output: k!(C),
                ..Fork::default()
            })
            .unwrap();
        let mut keyboard = create_test_keyboard_with_config(behavior);
        keyboard.keymap.activate_layer(1);
        keyboard
            .process_inner(KeyboardEvent::virtual_key(HidKeyCode::Right as u8, true))
            .await;
        keyboard
            .process_inner(KeyboardEvent::virtual_key(HidKeyCode::Right as u8, false))
            .await;
        assert!(keyboard.registered.is_empty());
        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, true))
            .await;
        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::Up, true))
            .await;
        assert_eq!(&keyboard.held_keycodes()[..2], &[HidKeyCode::Right, HidKeyCode::Up]);
        assert!(keyboard.held_buffer.is_empty());
        assert!(keyboard.fork_states.iter().all(Option::is_none));
        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, false))
            .await;
        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::Up, false))
            .await;
        assert!(keyboard.registered.is_empty());
    });
}

#[test]
fn replacing_a_held_combo_does_not_swallow_the_new_combos_keys() {
    block_on(async {
        let mut behavior = BehaviorConfig::default();
        behavior.combo.combos[0] = Some(Combo::new(combo::ComboConfig::new([k!(J), k!(K)], k!(Escape), None)));
        let mut keyboard = create_test_keyboard_with_config(behavior);
        let (j, k, d) = ((2, 7), (2, 8), (2, 3));

        // Trigger J+K, then let the host replace the slot with J+L while it is held.
        keyboard.process_inner(KeyboardEvent::key(j.0, j.1, true)).await;
        keyboard.process_inner(KeyboardEvent::key(k.0, k.1, true)).await;
        let new_combo = Combo::new(combo::ComboConfig::new([k!(J), k!(L)], k!(Escape), None));
        assert!(keyboard.keymap.set_combo(0, Some(new_combo)));
        keyboard.process_inner(KeyboardEvent::key(j.0, j.1, false)).await;
        keyboard.process_inner(KeyboardEvent::key(k.0, k.1, false)).await;

        // J then D: D interrupts the pending J+L combo, so J must reach the host.
        keyboard.process_inner(KeyboardEvent::key(j.0, j.1, true)).await;
        keyboard.process_inner(KeyboardEvent::key(d.0, d.1, true)).await;
        assert!(keyboard.held_keycodes().contains(&HidKeyCode::J));
    });
}

#[test]
fn repeated_direct_presses_do_not_release_physical_keys() {
    block_on(async {
        let mut keyboard = create_test_keyboard();
        for keycode in [HidKeyCode::Right, HidKeyCode::LShift] {
            keyboard.keymap.set_action_at(
                KeyboardEventSource::key_pos(0, 0),
                0,
                KeyAction::Single(Action::Key(KeyCode::Hid(keycode))),
            );
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::keycode(keycode, true)).await;
            keyboard.process_inner(KeyboardEvent::keycode(keycode, true)).await;
            assert_eq!(keyboard.registered.len(), 2);
            keyboard.process_inner(KeyboardEvent::keycode(keycode, false)).await;
            assert_eq!(keyboard.registered.len(), 1);
            assert_eq!(keyboard.registered[0].source, KeyboardEventSource::key_pos(0, 0));
            keyboard.process_inner(KeyboardEvent::keycode(keycode, false)).await;
            assert_eq!(keyboard.registered.len(), 1);
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert!(keyboard.registered.is_empty());
        }
    });
}

#[cfg(not(feature = "_no_usb"))]
#[test]
fn direct_keycodes_use_normal_oneshot_and_consumer_execution() {
    use rmk_types::connection::UsbState;
    use rmk_types::keycode::ConsumerKey;

    use crate::channel::USB_REPORT_CHANNEL;
    use crate::osm;

    block_on(async {
        let mut keyboard = create_test_keyboard();
        crate::state::set_usb_state(UsbState::Configured);
        USB_REPORT_CHANNEL.clear();
        // Arm OSM(LShift): press and release it before the direct keycode.
        let osm_pos = KeyboardEventSource::Key(KeyPos { row: 0, col: 0 });
        keyboard
            .keymap
            .set_action_at(osm_pos, 0, osm!(ModifierCombination::LSHIFT));
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert!(USB_REPORT_CHANNEL.try_receive().is_err());
        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, true))
            .await;
        let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(report.modifier, 2);
        assert_eq!(report.keycodes[0], HidKeyCode::Right as u8);
        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, false))
            .await;
        let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(report.modifier, 0);
        assert_eq!(report.keycodes, [0; 6]);
        // The default Sticky modifier is consumed by the direct key's release.
        assert_eq!(keyboard.sticky_key_state.modifiers(true), ModifierCombination::new());

        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::AudioVolUp, true))
            .await;
        let Report::MediaKeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!({ report.usage_id }, u16::from(ConsumerKey::VolumeIncrement));
        keyboard
            .process_inner(KeyboardEvent::keycode(HidKeyCode::AudioVolUp, false))
            .await;
        let Report::MediaKeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!({ report.usage_id }, 0);
    });
}

#[test]
fn test_register_key() {
    let main = async {
        let mut keyboard = create_test_keyboard();
        keyboard.register_key(
            HidKeyCode::A,
            ModifierCombination::new(),
            KeyboardEvent::key(2, 1, true),
        );
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);
    };
    block_on(main);
}

#[test]
fn test_basic_key_press_release() {
    let main = async {
        let mut keyboard = create_test_keyboard();

        // Press A key
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Grave); // A key's HID code is 0x04

        // Release A key
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
    };
    block_on(main);
}

#[test]
fn test_modifier_key() {
    let main = async {
        let mut keyboard = create_test_keyboard();

        // Press Shift key
        keyboard.register_key(
            HidKeyCode::LShift,
            ModifierCombination::new(),
            KeyboardEvent::key(3, 0, true),
        );
        assert_eq!(
            keyboard.held_modifiers(),
            ModifierCombination::new().with_left_shift(true)
        ); // Left Shift's modifier bit is 0x02

        // Release Shift key
        keyboard.unregister_key(
            HidKeyCode::LShift,
            ModifierCombination::new(),
            KeyboardEvent::key(3, 0, false),
        );
        assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
    };
    block_on(main);
}

#[test]
fn test_multiple_keys() {
    let main = async {
        let mut keyboard = create_test_keyboard();

        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert!(keyboard.held_keycodes().contains(&HidKeyCode::Grave));

        keyboard.process_inner(KeyboardEvent::key(1, 0, true)).await;
        assert!(
            keyboard.held_keycodes().contains(&HidKeyCode::Grave)
                && keyboard.held_keycodes().contains(&HidKeyCode::Tab)
        );

        keyboard.process_inner(KeyboardEvent::key(1, 0, false)).await;
        assert!(
            keyboard.held_keycodes().contains(&HidKeyCode::Grave)
                && !keyboard.held_keycodes().contains(&HidKeyCode::Tab)
        );

        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert!(!keyboard.held_keycodes().contains(&HidKeyCode::Grave));
        assert!(keyboard.held_keycodes().iter().all(|&k| k == HidKeyCode::No));
    };

    block_on(main);
}

#[test]
fn test_repeat_key_single() {
    let main = async {
        let mut keyboard = create_test_keyboard();
        keyboard.keymap.set_action_at(
            KeyboardEventSource::Key(KeyPos { row: 0, col: 0 }),
            0,
            KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Again))),
        );

        // first press ever of the Again issues KeyCode:No
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No); // A key's HID code is 0x04

        // Press A key
        keyboard.process_inner(KeyboardEvent::key(2, 0, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Escape); // A key's HID code is 0x04

        // Release A key
        keyboard.process_inner(KeyboardEvent::key(2, 0, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // after another key is pressed, that key is repeated
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Escape); // A key's HID code is 0x04

        // releasing the repeat key
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No); // A key's HID code is 0x04

        // Press S key
        keyboard.process_inner(KeyboardEvent::key(1, 2, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::W); // A key's HID code is 0x04

        // after another key is pressed, that key is repeated
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::W); // A key's HID code is 0x04
    };
    block_on(main);
}

#[test]
fn test_repeat_key_th() {
    let main = async {
        let mut keyboard = create_test_keyboard();
        keyboard.keymap.set_action_at(
            KeyboardEventSource::Key(KeyPos { row: 0, col: 0 }),
            0,
            KeyAction::TapHold(
                Action::Key(KeyCode::Hid(HidKeyCode::F)),
                Action::Key(KeyCode::Hid(HidKeyCode::Again)),
                Default::default(),
            ),
        );
        keyboard.keymap.set_action_at(
            KeyboardEventSource::Key(KeyPos { row: 2, col: 1 }),
            0,
            KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
        );
        keyboard.keymap.set_action_at(
            KeyboardEventSource::Key(KeyPos { row: 2, col: 2 }),
            0,
            KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::S))),
        );

        // Press down F
        // first press ever of the Again issues KeyCode:No
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        keyboard.send_keyboard_report_with_resolved_modifiers(true).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        // Release F
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;

        // Press A key
        keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);

        // Release A key
        keyboard.process_inner(KeyboardEvent::key(2, 1, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // Release F
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;

        // Here release event should make again into hold

        // Skip ahead 200ms of virtual time.
        embassy_time::MockDriver::get().advance(Duration::from_millis(200));
        // after another key is pressed, that key is repeated
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        force_timeout_first_hold(&mut keyboard).await;

        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);

        // releasing the repeat key
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // Press S key
        keyboard.process_inner(KeyboardEvent::key(2, 2, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::S);

        // after another key is pressed, that key is repeated
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::S);
    };
    block_on(main);
}

#[test]
fn test_key_action_transparent() {
    let main = async {
        let mut keyboard = create_test_keyboard();

        // Activate layer 1
        keyboard
            .process_action_layer_switch(1, KeyboardEvent::key(0, 0, true))
            .await;

        // Press Transparent key (Q on lower layer)
        keyboard.process_inner(KeyboardEvent::key(1, 1, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Q); // Q key's HID code is 0x14

        // Release Transparent key
        keyboard.process_inner(KeyboardEvent::key(1, 1, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
    };
    block_on(main);
}

#[test]
fn test_key_action_no() {
    let main = async {
        let mut keyboard = create_test_keyboard();

        // Press No key
        keyboard.process_inner(KeyboardEvent::key(4, 3, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // Release No key
        keyboard.process_inner(KeyboardEvent::key(4, 3, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
    };
    block_on(main);
}

#[test]
fn test_fork_with_held_modifier() {
    let main = async {
        //{ trigger = "Dot", negative_output = "Dot", positive_output = "WM(Semicolon, LShift)", match_any = "LShift|RShift" },
        let fork1 = Fork {
            trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
            negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
            positive_output: KeyAction::Single(Action::KeyWithModifier(
                HidKeyCode::Semicolon,
                ModifierCombination::default().with_left_shift(true),
            )),
            match_any: StateBits {
                modifiers: ModifierCombination::default()
                    .with_left_shift(true)
                    .with_right_shift(true),
                leds: LedIndicator::default(),
                mouse: MouseButtons::default(),
            },
            match_none: StateBits::default(),
            kept_modifiers: ModifierCombination::default(),
            bindable: false,
            layers: u32::MAX,
        };

        //{ trigger = "Comma", negative_output = "Comma", positive_output = "Semicolon", match_any = "LShift|RShift" },
        let fork2 = Fork {
            trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
            negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
            positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
            match_any: StateBits {
                modifiers: ModifierCombination::default()
                    .with_left_shift(true)
                    .with_right_shift(true),
                leds: LedIndicator::default(),
                mouse: MouseButtons::default(),
            },
            match_none: StateBits::default(),
            kept_modifiers: ModifierCombination::default(),
            bindable: false,
            layers: u32::MAX,
        };

        let mut keyboard = create_test_keyboard_with_forks(fork1, fork2);

        // Press Dot key, by itself it should emit '.'
        keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Dot);

        // Release Dot key
        keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // Press LShift key
        keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;

        // Press Dot key, with shift it should emit ':'
        keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
        assert_eq!(
            keyboard.resolve_modifiers(true),
            ModifierCombination::new().with_left_shift(true)
        );
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

        //Release Dot key
        keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        assert_eq!(
            keyboard.resolve_modifiers(false),
            ModifierCombination::new().with_left_shift(true)
        );

        // Release LShift key
        keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
        assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
        assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());

        // Press Comma key, by itself it should emit ','
        keyboard.process_inner(KeyboardEvent::key(3, 8, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Comma);

        // Release Dot key
        keyboard.process_inner(KeyboardEvent::key(3, 8, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

        // Press LShift key
        keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;

        // Press Comma key, with shift it should emit ';' (shift is suppressed)
        keyboard.process_inner(KeyboardEvent::key(3, 8, true)).await;
        assert_eq!(keyboard.resolve_modifiers(true), ModifierCombination::new());
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

        // Release Comma key, shift is still held
        keyboard.process_inner(KeyboardEvent::key(3, 8, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        assert_eq!(
            keyboard.resolve_modifiers(false),
            ModifierCombination::new().with_left_shift(true)
        );

        // Release LShift key
        keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
        assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
        assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
    };

    block_on(main);
}
#[test]
fn test_fork_with_held_mouse_button() {
    let main = async {
        //{ trigger = "Z", negative_output = "MouseBtn5", positive_output = "C", match_any = "LCtrl|RCtrl|LShift|RShift", kept_modifiers="LShift|RShift" },
        let fork1 = Fork {
            trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Z))),
            negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn5))),
            positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::C))),
            match_any: StateBits {
                modifiers: ModifierCombination::default()
                    .with_left_ctrl(true)
                    .with_right_ctrl(true)
                    .with_left_shift(true)
                    .with_right_shift(true),
                leds: LedIndicator::default(),
                mouse: MouseButtons::default(),
            },
            match_none: StateBits::default(),
            kept_modifiers: ModifierCombination::default()
                .with_left_shift(true)
                .with_right_shift(true),
            bindable: false,
            layers: u32::MAX,
        };

        //{ trigger = "A", negative_output = "S", positive_output = "D", match_any = "MouseBtn5" },
        let fork2 = Fork {
            trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
            negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::S))),
            positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::D))),
            match_any: StateBits {
                modifiers: ModifierCombination::default(),
                leds: LedIndicator::default(),
                mouse: MouseButtons::default().with_button5(true),
            },
            match_none: StateBits::default(),
            kept_modifiers: ModifierCombination::default(),
            bindable: false,
            layers: u32::MAX,
        };

        let mut keyboard = create_test_keyboard_with_forks(fork1, fork2);

        // disable th on a
        keyboard.keymap.set_action_at(
            KeyboardEventSource::Key(KeyPos { row: 2, col: 1 }),
            0,
            KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
        );

        // Press Z key, by itself it should emit 'MouseBtn5'
        keyboard.process_inner(KeyboardEvent::key(3, 1, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        assert_eq!(keyboard.mouse.buttons, 1u8 << 4); // MouseBtn5

        // Release Z key
        keyboard.process_inner(KeyboardEvent::key(3, 1, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        assert_eq!(keyboard.mouse.buttons, 0);

        // Press LCtrl key
        keyboard.process_inner(KeyboardEvent::key(4, 0, true)).await;
        // Press LShift key
        keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
        assert_eq!(
            keyboard.resolve_modifiers(true),
            ModifierCombination::new().with_left_ctrl(true).with_left_shift(true)
        );

        // Press 'Z' key, with Ctrl it should emit 'C', with suppressed ctrl, but kept shift
        keyboard.process_inner(KeyboardEvent::key(3, 1, true)).await;
        assert_eq!(
            keyboard.resolve_modifiers(true),
            ModifierCombination::new().with_left_shift(true)
        );
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::C);
        assert_eq!(keyboard.mouse.buttons, 0);

        // Release 'Z' key, suppression of ctrl is removed
        keyboard.process_inner(KeyboardEvent::key(3, 1, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        assert_eq!(
            keyboard.resolve_modifiers(false),
            ModifierCombination::new().with_left_ctrl(true).with_left_shift(true)
        );

        // Release LCtrl key
        keyboard.process_inner(KeyboardEvent::key(4, 0, false)).await;
        assert_eq!(
            keyboard.resolve_modifiers(false),
            ModifierCombination::new().with_left_shift(true)
        );

        // Release LShift key
        keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
        assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());

        // Press 'A' key, by itself it should emit 'S'
        keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::S);

        // Release 'A' key
        keyboard.process_inner(KeyboardEvent::key(2, 1, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
        assert_eq!(keyboard.mouse.buttons, 0);

        // Skip ahead 200ms of virtual time.
        embassy_time::MockDriver::get().advance(Duration::from_millis(200));

        // Press Z key, by itself it should emit 'MouseBtn5'
        keyboard.process_inner(KeyboardEvent::key(3, 1, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        assert_eq!(keyboard.mouse.buttons, 1u8 << 4); // MouseBtn5 //this fails, but ok in debug - why?

        // Press 'A' key, with 'MouseBtn5' it should emit 'D'
        keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::D);

        // Release Z (MouseBtn1) key, 'D' is still held
        keyboard.process_inner(KeyboardEvent::key(3, 1, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::D);

        // Release 'A' key -> releases 'D'
        keyboard.process_inner(KeyboardEvent::key(2, 1, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
    };

    block_on(main);
}

#[test]
fn sticky_modifier_only_releases_after_macro_modifier_takeover() {
    block_on(async {
        let keymap = create_test_keyboard().keymap;
        let mut keyboard = Keyboard::<true, false, false>::new_with_sticky_shapes(keymap);
        for pressed in [true, false] {
            keyboard
                .process_action_sticky_key(
                    Action::Modifier(ModifierCombination::LCTRL),
                    u8::MAX,
                    KeyboardEvent::key(0, 0, pressed),
                    Instant::now(),
                )
                .await;
        }
        keyboard
            .process_key_action_normal(
                Action::Key(KeyCode::Hid(HidKeyCode::LShift)),
                KeyboardEvent {
                    source: KeyboardEventSource::Macro,
                    pressed: true,
                },
            )
            .await;
        for pressed in [true, false] {
            keyboard
                .process_key_action_normal(
                    Action::Modifier(ModifierCombination::LALT),
                    KeyboardEvent::key(0, 2, pressed),
                )
                .await;
        }
        assert_eq!(
            keyboard.last_modifier_report.modifiers,
            ModifierCombination::LCTRL | ModifierCombination::LSHIFT
        );
        for pressed in [true, false] {
            keyboard
                .process_key_action_normal(
                    Action::Modifier(ModifierCombination::LSHIFT),
                    KeyboardEvent::key(0, 1, pressed),
                )
                .await;
        }
        assert_eq!(keyboard.last_modifier_report.modifiers, ModifierCombination::new());
        assert_eq!(keyboard.sticky_key_state.modifiers(true), ModifierCombination::new());
    });
}
