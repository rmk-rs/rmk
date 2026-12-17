//! Profile-key gestures, which a scenario cannot observe: the harness records
//! what the keyboard sent the BLE profile task.

use rmk::test_support::test_block_on;
use rmk::types::action::{Action, KeyAction};
use rmk::types::keycode::{HidKeyCode, KeyCode};
use rmk::{a, k, lt};

use crate::simulator::SimKeyboard;

const USER0: KeyAction = KeyAction::Single(Action::User(0));

#[test]
fn held_profile_key_requests_pairing_after_5s() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[USER0]]]).build().await;
        keyboard.press(0, 0).delay(5100).release(0, 0).run().await;
        assert_eq!(keyboard.ble_profile_actions(), ["Switch(0)", "Disconnect(0)"]);
    });
}

#[test]
fn intervening_key_cancels_the_hold() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[USER0, k!(A)]]]).build().await;
        keyboard
            .press(0, 0)
            .delay(100)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .release(0, 0)
            .delay(5200)
            .run()
            .await;
        assert_eq!(keyboard.ble_profile_actions(), ["Switch(0)"]);
    });
}

// Typing over a held profile key cancels the gesture: the key stays down past
// the 5s mark, so only the intervening press can disarm it.
#[test]
fn key_pressed_while_the_profile_key_is_down_cancels_pairing() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[USER0, k!(A)]]]).build().await;
        keyboard
            .press(0, 0)
            .delay(100)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .delay(5200)
            .release(0, 0)
            .run()
            .await;
        assert_eq!(keyboard.ble_profile_actions(), ["Switch(0)"]);
    });
}

// Regression: the tap side of a tap-hold armed the hold on its synthesized
// press, nothing disarmed it, and the bond was wiped after 5s of idle.
#[test]
fn tapped_profile_key_action_does_not_clear_its_bond() {
    test_block_on(async {
        let tap_hold = KeyAction::TapHold(Action::User(0), Action::Key(KeyCode::Hid(HidKeyCode::Z)), u8::MAX);
        let mut keyboard = SimKeyboard::builder([[[tap_hold]]]).build().await;
        keyboard.tap(0, 0, 20).delay(5200).run().await;
        assert_eq!(keyboard.ble_profile_actions(), ["Switch(0)"]);
    });
}

// Regression: a profile key queued behind a deciding layer-tap armed its hold only when
// replayed, after the key typed over it had passed, so nothing cancelled it.
#[test]
fn key_typed_over_a_queued_profile_key_cancels_pairing() {
    test_block_on(async {
        let layers = [
            [[lt!(1, B), a!(No), k!(A)]],
            [[a!(Transparent), USER0, a!(Transparent)]],
        ];
        let mut keyboard = SimKeyboard::builder(layers).build().await;
        keyboard
            .press(0, 0)
            .press(0, 1)
            .tap(0, 2, 10)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .delay(5300)
            .release(0, 1)
            .release(0, 0)
            .run()
            .await;
        assert_eq!(keyboard.ble_profile_actions(), ["Switch(0)"]);
    });
}

// Regression: a release that passed the deciding layer-tap went out before the queued
// profile key, so its replay saw no queued input and armed the hold anyway.
#[test]
fn key_released_over_a_queued_profile_key_cancels_pairing() {
    test_block_on(async {
        let layers = [
            [[k!(A), lt!(1, B), a!(No)]],
            [[a!(Transparent), a!(Transparent), USER0]],
        ];
        let mut keyboard = SimKeyboard::builder(layers).build().await;
        keyboard
            .press(0, 0)
            .expect_keys([HidKeyCode::A])
            .press(0, 1)
            .press(0, 2)
            .delay(10)
            .release(0, 0)
            .expect_keys([])
            .delay(5300)
            .release(0, 2)
            .release(0, 1)
            .run()
            .await;
        assert_eq!(keyboard.ble_profile_actions(), ["Switch(0)"]);
    });
}
