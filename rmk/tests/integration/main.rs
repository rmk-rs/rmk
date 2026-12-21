//! rmk's only test target, named `integration` after this directory.
//!
//! [`simulator`] is the harness every case runs on. `run_tests!` expands each
//! `scenarios/*.toml` into a `mod` of keyboard-behavior tests;
//! `scenarios/README.md` documents their syntax. [`rynk`], [`vial`], and
//! [`ble_profile`] hold what a scenario file cannot express: wire-protocol
//! writes interleaved with matrix input, and what the BLE profile task received.

// The harness offers the whole step vocabulary, and each feature row plays a
// subset of it — so per-row dead code is expected, not a finding.
#![allow(dead_code)]

mod simulator;

#[cfg(feature = "_ble")]
mod ble_profile;
#[cfg(feature = "rynk")]
mod rynk;
#[cfg(feature = "vial")]
mod vial;

rmk_macro::run_tests!("tests/scenarios");

// A Rust Tap(OSL(1)) queued behind a held MT still arms layer 1 for a key pressed
// after an earlier plain key releases before the MT resolves.
#[test]
fn explicit_tap_osl_survives_an_earlier_keys_release() {
    use rmk::test_support::test_block_on;
    use rmk::types::action::{Action, KeyAction};
    use rmk::types::keycode::HidKeyCode;
    use rmk::types::modifier::ModifierCombination;
    use rmk::{a, k, mt};

    use crate::simulator::SimKeyboard;
    test_block_on(async {
        let layers = [
            [[
                k!(A),
                mt!(B, ModifierCombination::LSHIFT),
                KeyAction::Tap(Action::OneShotLayer(1)),
                k!(A),
            ]],
            [[a!(Transparent), a!(Transparent), a!(Transparent), k!(C)]],
        ];
        let mut keyboard = SimKeyboard::builder(layers).build().await;
        keyboard
            .press(0, 0)
            .delay(10)
            .press(0, 1)
            .delay(10)
            .press(0, 2)
            .delay(30)
            .release(0, 0)
            .delay(10)
            .press(0, 3)
            .delay(300)
            .release(0, 3)
            .release(0, 2)
            .delay(10)
            .release(0, 1)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .expect_keys_with_mods(ModifierCombination::LSHIFT.into_bits(), [])
            .expect_keys_with_mods(ModifierCombination::LSHIFT.into_bits(), [HidKeyCode::C])
            .expect_keys_with_mods(ModifierCombination::LSHIFT.into_bits(), [])
            .expect_keys([])
            .run()
            .await;
    });
}

// A Rust Tap binding can arm OSL before its physical key goes up; releasing an earlier
// key does not consume that OSL before the next key uses layer 1.
#[test]
fn explicit_tap_osl_survives_earlier_release_without_queue() {
    use rmk::test_support::test_block_on;
    use rmk::types::action::{Action, KeyAction};
    use rmk::types::keycode::HidKeyCode;
    use rmk::{a, k};

    use crate::simulator::SimKeyboard;
    test_block_on(async {
        let layers = [
            [[k!(A), KeyAction::Tap(Action::OneShotLayer(1)), k!(A)]],
            [[a!(Transparent), a!(Transparent), k!(C)]],
        ];
        let mut keyboard = SimKeyboard::builder(layers).build().await;
        keyboard
            .press(0, 0)
            .delay(10)
            .press(0, 1)
            .delay(10)
            .release(0, 0)
            .delay(10)
            .press(0, 2)
            .delay(10)
            .release(0, 2)
            .release(0, 1)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .run()
            .await;
    });
}
