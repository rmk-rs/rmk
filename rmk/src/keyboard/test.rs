use embassy_time::Duration;
use rmk_types::action::{KeyAction, TouchAction, TouchGesture};
use rmk_types::fork::{Fork, StateBits};
use rmk_types::key_position::KeyPos;
use rmk_types::led_indicator::LedIndicator;
use rmk_types::modifier::ModifierCombination;
use rmk_types::morse::{MorseMode, MorseProfile};
use rmk_types::mouse_button::MouseButtons;

use super::*;
use crate::config::behavior::Combo;
use crate::config::{BehaviorConfig, ForksConfig, PositionalConfig};
use crate::event::{KeyboardEvent, KeyboardEventSource, TouchPos};
use crate::test_support::test_block_on as block_on;
use crate::{a, k, layer, mo, th, thp};

impl Keyboard<'_> {
    fn held_keycodes(&self) -> [HidKeyCode; 6] {
        self.report_keycodes().map(|c| HidKeyCode::from_repr(c).unwrap())
    }
}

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

#[cfg(not(feature = "_no_usb"))]
#[test]
fn plain_release_clears_the_report_while_tap_hold_is_still_pending() {
    use rmk_types::connection::UsbState;

    use crate::channel::USB_REPORT_CHANNEL;

    let mut config = BehaviorConfig::default();
    config.morse.default_profile = MorseProfile::new(Some(false), Some(MorseMode::Normal), Some(500), None);
    let mut keyboard = create_test_keyboard_with_config(config);
    block_on(async {
        crate::state::set_usb_state(UsbState::Configured);
        USB_REPORT_CHANNEL.clear();
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await; // Grave
        let Report::KeyboardReport(press_grave) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(press_grave.keycodes[0], HidKeyCode::Grave as u8);
        keyboard.process_inner(KeyboardEvent::key(2, 2, true)).await; // MT(S, LGui)
        keyboard.process_inner(KeyboardEvent::key(1, 2, true)).await; // W
        keyboard.process_inner(KeyboardEvent::key(1, 2, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Grave);
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        let Report::KeyboardReport(release_grave) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(release_grave.keycodes, [0; 6]);
        assert!(USB_REPORT_CHANNEL.try_receive().is_err());
        assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
        assert!(keyboard.next_deadline().is_some());
    });
}

#[cfg(not(feature = "_no_usb"))]
#[test]
fn resolved_tap_releases_while_the_next_tap_hold_is_undecided() {
    use rmk_types::connection::UsbState;

    use crate::channel::USB_REPORT_CHANNEL;

    let mut config = BehaviorConfig::default();
    config.morse.default_profile = MorseProfile::new(Some(false), Some(MorseMode::Normal), Some(500), None);
    config.morse.enable_flow_tap = false;
    let mut keyboard = create_test_keyboard_with_config(config);
    block_on(async {
        crate::state::set_usb_state(UsbState::Configured);
        USB_REPORT_CHANNEL.clear();
        keyboard.process_inner(KeyboardEvent::key(2, 2, true)).await; // MT(S, LGui)
        keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await; // MT(A, LShift)
        keyboard.process_inner(KeyboardEvent::key(2, 2, false)).await;
        let Report::KeyboardReport(press_s) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(press_s.keycodes[0], HidKeyCode::S as u8);
        let Report::KeyboardReport(release_s) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(release_s.keycodes, [0; 6]);
        assert!(USB_REPORT_CHANNEL.try_receive().is_err());
        assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
        assert!(keyboard.next_deadline().is_some());
        keyboard.process_inner(KeyboardEvent::key(2, 1, false)).await;
        let Report::KeyboardReport(press_a) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(press_a.keycodes[0], HidKeyCode::A as u8);
        let Report::KeyboardReport(release_a) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(release_a.keycodes, [0; 6]);
        assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
    });
}

async fn force_timeout_first_hold(keyboard: &mut Keyboard<'static>) {
    let deadline = keyboard.next_deadline().unwrap();
    embassy_time::with_deadline(deadline + Duration::from_millis(1), keyboard.run_keyboard())
        .await
        .unwrap_err();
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
fn direct_keycodes_use_normal_sticky_and_consumer_execution() {
    use rmk_types::connection::UsbState;
    use rmk_types::keycode::ConsumerKey;

    use crate::channel::USB_REPORT_CHANNEL;

    block_on(async {
        let mut keyboard = create_test_keyboard();
        crate::state::set_usb_state(UsbState::Configured);
        USB_REPORT_CHANNEL.clear();
        let osm = KeyAction::Sticky(Action::Modifier(ModifierCombination::LSHIFT), 0);
        for pressed in [true, false] {
            let event = KeyboardEvent::key(3, 0, pressed);
            keyboard.held_buffer.push(HeldKey::input(event, osm, Instant::now()));
            keyboard.process_queued(None).await;
        }
        let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(report.modifier, 2);
        assert_eq!(report.keycodes, [0; 6]);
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
        assert_eq!(report.modifier, 2);
        assert_eq!(report.keycodes, [0; 6]);
        let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap() else {
            panic!()
        };
        assert_eq!(report.modifier, 0);
        assert_eq!(report.keycodes, [0; 6]);
        assert!(keyboard.stickies.is_empty());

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
fn other_reports_do_not_take_keyboard_slots() {
    use rmk_types::keycode::ConsumerKey;

    block_on(async {
        let mut keyboard = create_test_keyboard();
        for i in 0..keyboard.registered.capacity() as u8 {
            let event = KeyboardEvent::key(i / 14, i % 14, true);
            keyboard.update_output(event, Output::Other, ModifierCombination::new());
            keyboard
                .send_report(Report::MediaKeyboardReport(MediaKeyboardReport {
                    usage_id: ConsumerKey::VolumeIncrement.into(),
                }))
                .await;
        }
        keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
        keyboard.process_inner(KeyboardEvent::key(3, 1, true)).await;
        assert_eq!(keyboard.held_modifiers(), ModifierCombination::LSHIFT);
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Z);
    });
}

#[test]
fn test_register_key() {
    let main = async {
        let mut keyboard = create_test_keyboard();
        assert!(keyboard.update_hid_keycode(
            HidKeyCode::A,
            ModifierCombination::new(),
            KeyboardEvent::key(2, 1, true),
        ));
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
        keyboard
            .process_action(
                Action::Key(KeyCode::Hid(HidKeyCode::LShift)),
                KeyboardEvent::key(3, 0, true),
            )
            .await;
        assert_eq!(
            keyboard.held_modifiers(),
            ModifierCombination::new().with_left_shift(true)
        ); // Left Shift's modifier bit is 0x02

        // Release Shift key
        keyboard
            .process_action(
                Action::Key(KeyCode::Hid(HidKeyCode::LShift)),
                KeyboardEvent::key(3, 0, false),
            )
            .await;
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
        keyboard.keymap.activate_layer(1);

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

// Scenarios space steps apart, so they can't put these on one tick. D's press sits
// between TH(S, LGui)'s two presses in arrival order, ending the quick-tap window.
#[test]
fn same_tick_rollover_ends_the_quick_tap_window() {
    block_on(async {
        let mut behavior = BehaviorConfig::default();
        behavior.morse.default_profile = MorseProfile::const_default().with_quick_tap_timeout_ms(Some(200));
        let mut keyboard = create_test_keyboard_with_config(behavior);
        for (col, pressed) in [(2, true), (3, true), (2, false), (3, false), (2, true)] {
            keyboard.process_inner(KeyboardEvent::key(2, col, pressed)).await;
        }
        assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
        assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
        assert!(keyboard.next_deadline().is_some());
    });
}

// Control: when D is pressed before TH(S, LGui) on the same tick, only D's release
// sits between TH's two presses, so the quick-tap window survives.
#[test]
fn same_tick_release_of_earlier_key_keeps_the_quick_tap_window() {
    block_on(async {
        let mut behavior = BehaviorConfig::default();
        behavior.morse.default_profile = MorseProfile::const_default().with_quick_tap_timeout_ms(Some(200));
        let mut keyboard = create_test_keyboard_with_config(behavior);
        for (col, pressed) in [(3, true), (2, true), (3, false), (2, false), (2, true)] {
            keyboard.process_inner(KeyboardEvent::key(2, col, pressed)).await;
        }
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::S);
    });
}

#[test]
fn mouse_button_release_clears_state_while_tap_hold_is_still_pending() {
    block_on(async {
        let mut config = BehaviorConfig::default();
        config.morse.default_profile = MorseProfile::new(Some(false), Some(MorseMode::Normal), Some(500), None);
        let behavior_config: &'static mut BehaviorConfig = Box::leak(Box::new(config));
        let per_key_config: &'static PositionalConfig<1, 2> = Box::leak(Box::new(PositionalConfig::default()));
        let layers = [[[k!(MouseBtn1), crate::mt!(A, ModifierCombination::LCTRL)]]];
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
        let keymap = Box::leak(Box::new(KeyMap::new(data, behavior_config, per_key_config).await));
        let mut keyboard = Keyboard::new(keymap);

        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
        assert_eq!(keyboard.mouse.buttons, 1);
        keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert_eq!(keyboard.mouse.buttons, 0);
        assert!(keyboard.next_deadline().is_some());
    });
}

// Regression: a press on the same tick after a queued User key still left `UserHold::Idle(last)`
// with `last <= input_time`, so replaying the User key armed its 5s hold gesture even though
// another key followed it.
#[cfg(feature = "_ble")]
#[test]
fn same_tick_press_after_queued_user_key_cancels_user_hold() {
    block_on(async {
        let build = || async {
            let behavior: &'static mut BehaviorConfig = Box::leak(Box::new(BehaviorConfig::default()));
            let per_key: &'static PositionalConfig<1, 3> = Box::leak(Box::new(PositionalConfig::default()));
            let layers = [
                [[crate::lt!(1, B), a!(No), k!(A)]],
                [[a!(Transparent), KeyAction::Single(Action::User(0)), a!(Transparent)]],
            ];
            let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
            let keymap = Box::leak(Box::new(KeyMap::new(data, behavior, per_key).await));
            Keyboard::new(keymap)
        };

        // Positive control: queued User key with no following key arms its 5s hold.
        crate::channel::BLE_PROFILE_CHANNEL.clear();
        let mut control = build().await;
        control.process_inner(KeyboardEvent::key(0, 0, true)).await;
        control.process_inner(KeyboardEvent::key(0, 1, true)).await;
        embassy_time::MockDriver::get().advance(Duration::from_millis(300));
        control.process_queued(None).await;
        assert!(matches!(control.user_hold, UserHold::Pending(_, 0)));

        // Regression: same-tick press of A after User(0) cancels the 5s hold.
        crate::channel::BLE_PROFILE_CHANNEL.clear();
        let mut keyboard = build().await;
        keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
        keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
        keyboard.process_inner(KeyboardEvent::key(0, 2, true)).await;
        embassy_time::MockDriver::get().advance(Duration::from_millis(300));
        keyboard.process_queued(None).await;
        assert!(matches!(keyboard.user_hold, UserHold::Idle(_)));
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);
    });
}

// Regression: when held_buffer is already full, a combo candidate press mutated ComboState and was
// then dropped on push, losing the keystroke and leaving ComboState dirty.
#[test]
fn full_buffer_combo_candidate_press_is_not_dropped() {
    block_on(async {
        let mut config = BehaviorConfig::default();
        config.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new(
            [k!(V), k!(B)],
            k!(LShift),
            Some(0),
        )));
        let mut keyboard = create_test_keyboard_with_config(config);
        let now = Instant::now();
        for i in 0..16u8 {
            keyboard.held_buffer.push(HeldKey::new(
                KeyboardEventSource::Virtual(i),
                k!(A),
                KeyState::Held {
                    action: Action::No,
                    is_tap: false,
                },
                now,
                i,
            ));
        }
        assert!(keyboard.held_buffer.keys.is_full());

        // Press V (3, 4): must dispatch directly rather than being captured and dropped.
        keyboard.process_inner(KeyboardEvent::key(3, 4, true)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::V);

        // Free one slot and press B (3, 5) while V is still down so `V`'s release cannot mask a
        // dirty ComboState: B must not complete `[V, B] -> LShift` and must dispatch B on timeout.
        keyboard.held_buffer.keys.pop();
        keyboard.process_inner(KeyboardEvent::key(3, 5, true)).await;
        assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
        embassy_time::MockDriver::get().advance(Duration::from_millis(100));
        keyboard.process_queued(None).await;
        assert!(keyboard.held_keycodes().contains(&HidKeyCode::V));
        assert!(keyboard.held_keycodes().contains(&HidKeyCode::B));
        assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());

        keyboard.process_inner(KeyboardEvent::key(3, 4, false)).await;
        keyboard.process_inner(KeyboardEvent::key(3, 5, false)).await;
        assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
    });
}

// Regression: releasing a triggered combo when held_buffer is full of Held entries must unwind
// instead of dropping paused_combo_release; when blocked by an undecided key, it persists across
// process_queued calls until the buffer drains.
#[test]
fn paused_combo_release_unwinds_on_full_held_buffer() {
    block_on(async {
        let push_held = |kb: &mut Keyboard, range: core::ops::Range<u8>, now: Instant| {
            for i in range {
                kb.held_buffer.push(HeldKey::new(
                    KeyboardEventSource::Virtual(i),
                    k!(A),
                    KeyState::Held {
                        action: Action::No,
                        is_tap: false,
                    },
                    now,
                    i,
                ));
            }
        };

        // Case 1: 16 Held entries fill the buffer; two overlapping triggered combos sharing B
        // (V+B -> X and B+N -> Y). Releasing B pauses both final releases until a held key
        // frees a slot, then both unwind.
        let mut config = BehaviorConfig::default();
        config.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new([k!(V), k!(B)], k!(X), Some(0))));
        config.combo.combos[1] = Some(Combo::new(rmk_types::combo::Combo::new([k!(B), k!(N)], k!(Y), Some(0))));
        let mut kb = create_test_keyboard_with_config(config);
        kb.process_inner(KeyboardEvent::key(3, 4, true)).await;
        kb.process_inner(KeyboardEvent::key(3, 5, true)).await;
        kb.process_inner(KeyboardEvent::key(3, 6, true)).await;
        assert!(kb.held_keycodes().contains(&HidKeyCode::X));
        assert!(kb.held_keycodes().contains(&HidKeyCode::Y));
        push_held(&mut kb, 0..16, Instant::now());
        kb.process_inner(KeyboardEvent::key(3, 4, false)).await;
        kb.process_inner(KeyboardEvent::key(3, 6, false)).await;
        assert!(kb.held_keycodes().contains(&HidKeyCode::X));
        assert!(kb.held_keycodes().contains(&HidKeyCode::Y));
        kb.process_inner(KeyboardEvent::key(3, 5, false)).await;
        assert!(kb.held_keycodes().contains(&HidKeyCode::X));
        assert!(kb.held_keycodes().contains(&HidKeyCode::Y));
        assert!(kb.paused_combo_release.is_some());
        // A held key's release frees one slot; the queue drains it and retries the rest.
        kb.held_buffer.keys.pop();
        kb.process_queued(None).await;
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::No);
        assert!(kb.paused_combo_release.is_none());

        // Case 2: buffer stays full across process_queued calls (undecided multi-tap Morse with
        // WaitingCombo ahead of its own queued release); paused_combo_release persists until the
        // combo timeout lets the queue drain.
        let mut config = BehaviorConfig::default();
        config.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new([k!(V), k!(B)], k!(X), Some(0))));
        config.combo.combos[1] = Some(Combo::new(rmk_types::combo::Combo::new([k!(C), k!(N)], k!(Z), Some(0))));
        let mut morse = rmk_types::morse::Morse::default();
        let _ = morse.put(rmk_types::morse::TAP, Action::Key(KeyCode::Hid(HidKeyCode::A)));
        let _ = morse.put(
            rmk_types::morse::TAP.followed_by_tap(),
            Action::Key(KeyCode::Hid(HidKeyCode::D)),
        );
        let _ = config.morse.morses.push(morse);
        let behavior: &'static mut BehaviorConfig = Box::leak(Box::new(config));
        let per_key: &'static PositionalConfig<1, 5> = Box::leak(Box::new(PositionalConfig::default()));
        let layers = [[[KeyAction::Morse(0), k!(V), k!(B), k!(C), k!(N)]]];
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
        let keymap = Box::leak(Box::new(KeyMap::new(data, behavior, per_key).await));
        let mut kb = Keyboard::new(keymap);

        kb.process_inner(KeyboardEvent::key(0, 1, true)).await;
        kb.process_inner(KeyboardEvent::key(0, 2, true)).await;
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::X);
        let now = Instant::now();
        kb.held_buffer.push(HeldKey::new(
            KeyboardEvent::key(0, 0, true).source,
            KeyAction::Morse(0),
            KeyState::Pressed(rmk_types::morse::MorsePattern::default()),
            now,
            0,
        ));
        kb.held_buffer.push(HeldKey::new(
            KeyboardEvent::key(0, 3, true).source,
            k!(C),
            KeyState::WaitingCombo { reread_layer: false },
            now,
            1,
        ));
        kb.held_buffer.push(HeldKey::new(
            KeyboardEvent::key(0, 0, false).source,
            KeyAction::Morse(0),
            KeyState::Queued {
                pressed: false,
                reread_layer: false,
            },
            now,
            2,
        ));
        push_held(&mut kb, 0..13, now);
        assert!(kb.held_buffer.keys.is_full());
        kb.process_inner(KeyboardEvent::key(0, 1, false)).await;
        kb.process_inner(KeyboardEvent::key(0, 2, false)).await;
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::X);
        assert!(kb.paused_combo_release.is_some());
        embassy_time::MockDriver::get().advance(Duration::from_millis(100));
        kb.process_queued(None).await;
        assert!(!kb.held_keycodes().contains(&HidKeyCode::X));
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::C);
        assert!(kb.paused_combo_release.is_none());

        // Case 3: 15 Held entries + 1 WaitingCombo pressed under a held LShift combo; releasing
        // the LShift combo after pressing WaitingCombo must not unwind ahead of it.
        let mut config = BehaviorConfig::default();
        config.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new(
            [k!(V), k!(B)],
            k!(LShift),
            Some(0),
        )));
        config.combo.combos[1] = Some(Combo::new(rmk_types::combo::Combo::new([k!(C), k!(E)], k!(Z), Some(0))));
        let mut kb = create_test_keyboard_with_config(config);
        kb.process_inner(KeyboardEvent::key(3, 4, true)).await;
        kb.process_inner(KeyboardEvent::key(3, 5, true)).await;
        kb.process_inner(KeyboardEvent::key(3, 4, false)).await;
        assert_eq!(kb.held_modifiers(), ModifierCombination::LSHIFT);
        push_held(&mut kb, 0..15, Instant::now());
        // Press C (3, 3) as 16th entry (WaitingCombo) while LShift is still held, then release B.
        kb.process_inner(KeyboardEvent::key(3, 3, true)).await;
        assert!(kb.held_buffer.keys.is_full());
        embassy_time::MockDriver::get().advance(Duration::from_millis(10));
        kb.process_inner(KeyboardEvent::key(3, 5, false)).await;
        assert_eq!(kb.held_modifiers(), ModifierCombination::LSHIFT);
        assert!(kb.paused_combo_release.is_some());
        // Once C times out, C replays first (consuming LShift / freeing slot 16) and then LShift releases.
        embassy_time::MockDriver::get().advance(Duration::from_millis(100));
        kb.process_queued(None).await;
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::C);
        assert_eq!(kb.held_modifiers(), ModifierCombination::new());
        assert!(kb.paused_combo_release.is_none());
    });
}

// Regression: retrying a paused combo release after a Tap's 10ms wait must preserve the original
// release timestamp rather than stamping Instant::now().
#[test]
fn paused_combo_release_preserves_original_timestamp() {
    block_on(async {
        let mut config = BehaviorConfig::default();
        config.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new(
            [k!(V), k!(B)],
            crate::osl!(1),
            Some(0),
        )));
        let mut kb = create_test_keyboard_with_config(config);
        kb.process_inner(KeyboardEvent::key(3, 4, true)).await;
        kb.process_inner(KeyboardEvent::key(3, 5, true)).await;
        kb.process_inner(KeyboardEvent::key(3, 4, false)).await;

        let now = Instant::now();
        for i in 0..15u8 {
            kb.held_buffer.push(HeldKey::new(
                KeyboardEventSource::Virtual(i),
                k!(A),
                KeyState::Held {
                    action: Action::No,
                    is_tap: false,
                },
                now,
                i,
            ));
        }
        // 16th slot: a queued Tap(No) that waits 10ms and frees a slot without consuming OSL.
        kb.held_buffer.push(HeldKey::input(
            KeyboardEvent {
                source: KeyboardEventSource::Virtual(15),
                pressed: true,
            },
            KeyAction::Tap(Action::No),
            now,
        ));
        assert!(kb.held_buffer.keys.is_full());

        let release_time = Instant::now();
        kb.process_inner(KeyboardEvent::key(3, 5, false)).await;
        assert!(Instant::now() > release_time);
        let wait_timeout = Duration::from_millis(
            kb.keymap
                .sticky_profile(rmk_types::sticky::STICKY_PROFILE_DEFAULT)
                .wait_timeout_ms as u64,
        );
        assert_eq!(kb.next_sticky_deadline(), Some(release_time + wait_timeout));
    });
}

// Regression: a 16th-entry WaitingCombo press arriving while macro_holds_queue is active must
// still reread its layer after the queued layer switch ahead of it replays.
#[test]
fn full_buffer_waiting_combo_during_macro_holds_queue_rereads_layer() {
    block_on(async {
        let mut config = BehaviorConfig::default();
        config.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new([k!(C), k!(E)], k!(Z), Some(0))));
        config.keyboard_macros = &[&[MacroOp::Delay(50)]];
        let behavior: &'static mut BehaviorConfig = Box::leak(Box::new(config));
        let per_key: &'static PositionalConfig<1, 4> = Box::leak(Box::new(PositionalConfig::default()));
        let layers = [
            [[KeyAction::Single(Action::TriggerMacro(0)), mo!(1), k!(C), k!(E)]],
            [[a!(Transparent), a!(Transparent), k!(D), a!(Transparent)]],
        ];
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
        let keymap = Box::leak(Box::new(KeyMap::new(data, behavior, per_key).await));
        let mut kb = Keyboard::new(keymap);

        // Start a playing macro with a queued MO(1) and 14 Held keys (15/16 slots used).
        let now = Instant::now();
        for i in 0..14u8 {
            kb.held_buffer.push(HeldKey::new(
                KeyboardEventSource::Virtual(i),
                k!(A),
                KeyState::Held {
                    action: Action::No,
                    is_tap: false,
                },
                now,
                i,
            ));
        }
        kb.held_buffer
            .push(HeldKey::input(KeyboardEvent::key(0, 1, true), mo!(1), now));
        kb.process_action(Action::TriggerMacro(0), KeyboardEvent::key(0, 0, true))
            .await;
        assert!(kb.macro_holds_queue);
        assert_eq!(kb.held_buffer.keys.len(), 15);

        // 16th entry: WaitingCombo press of (0,2) fills the buffer, clearing macro_holds_queue and
        // replaying MO(1). When (0,2) falls through after combo timeout, it must reread layer 1 (D).
        kb.process_inner(KeyboardEvent::key(0, 2, true)).await;
        embassy_time::MockDriver::get().advance(Duration::from_millis(100));
        kb.process_queued(None).await;
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::D);
    });
}

// Regression: when `previous_morse` finishes a `Released` dance with `quick_tap_timeout` on a full
// buffer, the dead `QuickTap` must not overflow the re-queued press and the press must reread the
// layer activated by the finished dance.
#[test]
fn previous_morse_on_full_buffer_does_not_drop_press_and_rereads_layer() {
    block_on(async {
        let mut config = BehaviorConfig::default();
        config.morse.default_profile.set_quick_tap_timeout_ms(200);
        let mut morse = rmk_types::morse::Morse::default();
        let _ = morse.put(rmk_types::morse::TAP, Action::LayerToggle(2));
        let _ = morse.put(
            rmk_types::morse::TAP.followed_by_tap(),
            Action::Key(KeyCode::Hid(HidKeyCode::Z)),
        );
        let _ = config.morse.morses.push(morse);
        let behavior: &'static mut BehaviorConfig = Box::leak(Box::new(config));
        let per_key: &'static PositionalConfig<1, 2> = Box::leak(Box::new(PositionalConfig::default()));
        let layers = [
            [[k!(A), mo!(1)]],
            [[KeyAction::Morse(0), a!(Transparent)]],
            [[k!(C), a!(Transparent)]],
        ];
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
        let keymap = Box::leak(Box::new(KeyMap::new(data, behavior, per_key).await));
        let mut kb = Keyboard::new(keymap);

        // Tap (0,0) on layer 1 so it enters Released(TAP), then deactivate layer 1 (as a
        // background layer change or fork state change would) without interrupting Released(TAP).
        kb.keymap.activate_layer(1);
        kb.process_inner(KeyboardEvent::key(0, 0, true)).await;
        kb.process_inner(KeyboardEvent::key(0, 0, false)).await;
        kb.keymap.deactivate_layer(1);
        assert_eq!(kb.held_buffer.keys.len(), 1);

        let now = Instant::now();
        for i in 0..15u8 {
            kb.held_buffer.push(HeldKey::new(
                KeyboardEventSource::Virtual(i),
                k!(A),
                KeyState::Held {
                    action: Action::No,
                    is_tap: false,
                },
                now,
                i,
            ));
        }
        assert!(kb.held_buffer.keys.is_full());

        // Pressing (0,0) must finish Morse(0) -> TG(2), strip the dead QuickTap, re-queue (0,0),
        // and reread layer 2 (C).
        kb.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::C);
    });
}

// Regression: a WaitingCombo key pressed behind an earlier WaitingCombo non-morse layer switch
// (MO(1)) must reread layer 1 when both time out and fall through in order.
#[test]
fn waiting_combo_behind_waiting_combo_layer_switch_rereads_layer() {
    block_on(async {
        let mut config = BehaviorConfig::default();
        config.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new(
            [mo!(1), k!(W)],
            k!(X),
            Some(0),
        )));
        config.combo.combos[1] = Some(Combo::new(rmk_types::combo::Combo::new([k!(C), k!(E)], k!(Z), Some(0))));
        let behavior: &'static mut BehaviorConfig = Box::leak(Box::new(config));
        let per_key: &'static PositionalConfig<1, 4> = Box::leak(Box::new(PositionalConfig::default()));
        let layers = [
            [[mo!(1), k!(W), k!(C), k!(E)]],
            [[a!(Transparent), a!(Transparent), k!(D), a!(Transparent)]],
        ];
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
        let keymap = Box::leak(Box::new(KeyMap::new(data, behavior, per_key).await));
        let mut kb = Keyboard::new(keymap);

        kb.process_inner(KeyboardEvent::key(0, 0, true)).await;
        embassy_time::MockDriver::get().advance(Duration::from_millis(10));
        kb.process_inner(KeyboardEvent::key(0, 2, true)).await;
        embassy_time::MockDriver::get().advance(Duration::from_millis(100));
        kb.process_queued(None).await;
        assert_eq!(kb.held_keycodes()[0], HidKeyCode::D);
    });
}

#[test]
fn layer_activation_supports_layers_above_32() {
    block_on(async {
        let behavior_config: &'static mut BehaviorConfig = Box::leak(Box::new(BehaviorConfig::default()));
        let per_key_config: &'static PositionalConfig<1, 1> = Box::leak(Box::new(PositionalConfig::default()));
        let layers = [[[KeyAction::No; 1]; 1]; 35];
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
        let keymap = Box::leak(Box::new(KeyMap::new(data, behavior_config, per_key_config).await));
        let mut sub = crate::event::LayerChangeEvent::subscriber();
        while sub.try_next_message_pure().is_some() {}

        keymap.activate_layer(33);
        assert_eq!(keymap.active_layer(), 33);
        assert_eq!(sub.try_next_message_pure(), Some(crate::event::LayerChangeEvent(33)));

        keymap.deactivate_layer(33);
        assert_eq!(keymap.active_layer(), 0);
        assert_eq!(sub.try_next_message_pure(), Some(crate::event::LayerChangeEvent(0)));
    });
}

#[test]
fn sticky_layer_change_supports_layers_above_32() {
    block_on(async {
        let mut behavior = BehaviorConfig::default();
        behavior.sticky_key.default_profile.release_on.set_layer_change(true);
        let behavior_config: &'static mut BehaviorConfig = Box::leak(Box::new(behavior));
        let per_key_config: &'static PositionalConfig<1, 2> = Box::leak(Box::new(PositionalConfig::default()));
        let mut layers = [[[KeyAction::No; 2]; 1]; 35];
        layers[0][0] = [
            KeyAction::Single(Action::LayerOn(33)),
            KeyAction::Sticky(
                Action::Modifier(ModifierCombination::LSHIFT),
                rmk_types::sticky::STICKY_PROFILE_DEFAULT,
            ),
        ];
        layers[33][0] = [KeyAction::Transparent, KeyAction::Transparent];
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(layers)));
        let keymap = Box::leak(Box::new(KeyMap::new(data, behavior_config, per_key_config).await));
        let mut kb = Keyboard::new(keymap);

        // Armed on layer 33, leaving layer 33 releases the sticky modifier.
        kb.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(keymap.active_layer(), 33);
        kb.process_inner(KeyboardEvent::key(0, 1, true)).await;
        kb.process_inner(KeyboardEvent::key(0, 1, false)).await;
        assert_eq!(kb.resolve_modifiers(false), ModifierCombination::LSHIFT);
        kb.process_inner(KeyboardEvent::key(0, 0, false)).await;
        assert_eq!(keymap.active_layer(), 0);
        assert_eq!(kb.resolve_modifiers(false), ModifierCombination::new());

        // Armed on layer 0, entering layer 33 releases the sticky modifier.
        kb.process_inner(KeyboardEvent::key(0, 1, true)).await;
        kb.process_inner(KeyboardEvent::key(0, 1, false)).await;
        assert_eq!(kb.resolve_modifiers(false), ModifierCombination::LSHIFT);
        kb.process_inner(KeyboardEvent::key(0, 0, true)).await;
        assert_eq!(keymap.active_layer(), 33);
        assert_eq!(kb.resolve_modifiers(false), ModifierCombination::new());
        kb.process_inner(KeyboardEvent::key(0, 0, false)).await;
    });
}

#[test]
fn process_action_publishes_resolved_action_events() {
    use Action::*;
    use HidKeyCode as H;
    use KeyCode::Hid;
    use ModifierCombination as M;
    use SpecialKey::*;

    block_on(async {
        let mut keyboard = create_test_keyboard();
        let mut sub = ActionEvent::subscriber();
        while sub.try_next_message_pure().is_some() {}

        let cases = [
            (Key(Hid(H::No)), 0, true, No),
            (Modifier(M::new()), 0, true, No),
            (Special(Repeat), 0, true, No),
            (LayerOnWithModifier(1, M::new()), 0, true, LayerOn(1)),
            (Special(GraveEscape), 0, true, Key(Hid(H::Escape))),
            (Special(GraveEscape), 0, false, Key(Hid(H::Escape))),
            (Key(Hid(H::LShift)), 1, true, Modifier(M::LSHIFT)),
            (Special(GraveEscape), 0, true, Key(Hid(H::Grave))),
            (Key(Hid(H::LShift)), 1, false, Modifier(M::LSHIFT)),
            (Special(GraveEscape), 0, false, Key(Hid(H::Grave))),
            (Key(Hid(H::A)), 0, true, Key(Hid(H::A))),
            (Key(Hid(H::Again)), 0, true, Key(Hid(H::A))),
            (
                KeyWithModifier(H::Again, M::LSHIFT),
                0,
                true,
                KeyWithModifier(H::A, M::LSHIFT),
            ),
            (Special(Repeat), 0, true, Key(Hid(H::A))),
            (
                KeyWithModifier(H::LCtrl, M::LSHIFT),
                0,
                true,
                Modifier(M::LCTRL | M::LSHIFT),
            ),
            (KeyWithModifier(H::No, M::LALT), 0, true, Modifier(M::LALT)),
        ];

        for (input, col, pressed, expected) in cases {
            let event = KeyboardEvent::key(0, col, pressed);
            keyboard.process_action(input, event).await;
            assert_eq!(
                sub.try_next_message_pure(),
                Some(ActionEvent {
                    action: expected,
                    keyboard_event: event,
                })
            );
        }
    });
}
