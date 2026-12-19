//! Via/Vial host exchanges and their live-keyboard integration tests.

use rmk::config::BehaviorConfig;
use rmk::hid::{MouseReport, Report as HidReport};
use rmk::test_support::{test_block_on, to_via_keycode};
use rmk::types::action::{Action, EncoderAction, KeyAction};
use rmk::types::constants::{MACRO_SPACE_SIZE, MAX_MACROS};
use rmk::types::keyboard_macros::MacroOp;
use rmk::types::keycode::{HidKeyCode, KeyCode};
use rmk::{k, macros, text};
use rmk_types::protocol::vial::{
    SettingKey, VIA_PROTOCOL_VERSION, VIAL_EP_SIZE as REPORT, ViaCommand, VialCommand, VialDynamic,
};

use crate::simulator::SimKeyboard;

fn via(cmd: ViaCommand) -> [u8; REPORT] {
    let mut data = [0; REPORT];
    data[0] = cmd as u8;
    data
}

fn vial(cmd: VialCommand) -> [u8; REPORT] {
    let mut data = via(ViaCommand::Vial);
    data[1] = cmd as u8;
    data
}

fn dynamic(op: VialDynamic, index: u8) -> [u8; REPORT] {
    let mut data = vial(VialCommand::DynamicEntryOp);
    data[2..4].copy_from_slice(&[op as u8, index]);
    data
}

impl SimKeyboard {
    fn echo(&mut self, request: [u8; REPORT]) {
        self.host_exchange(request, request);
    }

    fn echo_with_status(&mut self, request: [u8; REPORT]) {
        let mut expected = request;
        expected[0] = 0;
        self.host_exchange(request, expected);
    }

    fn set_behavior(&mut self, setting: SettingKey, value: u16) {
        let mut request = vial(VialCommand::SetBehaviorSetting);
        request[2..4].copy_from_slice(&(setting as u16).to_le_bytes());
        request[4..6].copy_from_slice(&value.to_le_bytes());
        self.echo(request)
    }

    fn set_combo<const N: usize>(&mut self, index: u8, actions: [KeyAction; N], output: KeyAction) {
        let mut request = dynamic(VialDynamic::DynamicVialComboSet, index);
        const MAX: usize = rmk::test_support::MAX_COMBO_KEYS;
        assert!(N <= MAX);
        for (idx, action) in actions.into_iter().enumerate() {
            let start = 4 + idx * 2;
            request[start..start + 2].copy_from_slice(&to_via_keycode(action).to_le_bytes());
        }
        request[4 + MAX * 2..6 + MAX * 2].copy_from_slice(&to_via_keycode(output).to_le_bytes());
        self.echo_with_status(request)
    }
}

#[test]
fn protocol_version_round_trips() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[k!(A)]]]).build().await;
        let request = via(ViaCommand::GetProtocolVersion);
        let mut reply = request;
        reply[1..3].copy_from_slice(&VIA_PROTOCOL_VERSION.to_be_bytes());
        keyboard.host_exchange(request, reply);
        keyboard.run().await;
    });
}

#[test]
fn keymap_write_changes_the_key() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[k!(A)]]]).build().await;
        let mut request = via(ViaCommand::DynamicKeymapSetKeyCode);
        request[1..4].copy_from_slice(&[0, 0, 0]);
        request[4..6].copy_from_slice(&to_via_keycode(k!(B)).to_be_bytes());
        keyboard.echo(request);
        keyboard
            .tap(0, 0, 10)
            .expect_keys([HidKeyCode::B])
            .expect_keys([])
            .run()
            .await;
    });
}

#[test]
fn vial_mouse_speed_codes_round_trip_and_select_three_distinct_rates() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[k!(A), k!(MouseRight)]]]).build().await;
        let movement = |x| {
            HidReport::MouseReport(MouseReport {
                x,
                ..Default::default()
            })
        };
        // With the default 600 counts/s cursor, a 10ms hold adds 1, 3 or 12 counts after the first step.
        for (code, delta) in [(0xddu16, 1), (0xde, 3), (0xdf, 12)] {
            let mut write = via(ViaCommand::DynamicKeymapSetKeyCode);
            write[4..6].copy_from_slice(&code.to_be_bytes());
            keyboard.echo(write);
            let read = via(ViaCommand::DynamicKeymapGetKeyCode);
            let mut reply = read;
            reply[4..6].copy_from_slice(&code.to_be_bytes());
            keyboard.host_exchange(read, reply);
            keyboard
                .press(0, 0)
                .tap(0, 1, 10)
                .release(0, 0)
                .expect_report(movement(1))
                .expect_report(movement(delta));
        }
        keyboard.run().await;
    });
}

#[test]
fn encoder_write_changes_the_knob() {
    test_block_on(async {
        let action = EncoderAction::new(k!(C), k!(D));
        let mut keyboard = SimKeyboard::builder([[[k!(A)]]])
            .encoders([[EncoderAction::new(k!(A), k!(B))]])
            .build()
            .await;
        for (direction, key) in [(1, action.clockwise), (0, action.counter_clockwise)] {
            let mut request = vial(VialCommand::SetEncoder);
            request[2..5].copy_from_slice(&[0, 0, direction]);
            request[5..7].copy_from_slice(&to_via_keycode(key).to_be_bytes());
            keyboard.echo(request);
        }
        keyboard
            .rotary_cw(0)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .rotary_ccw(0)
            .expect_keys([HidKeyCode::D])
            .expect_keys([])
            .run()
            .await;
    });
}

#[test]
fn rejects_out_of_range_and_unknown_requests() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[k!(A)]]])
            .encoders([[EncoderAction::new(k!(A), k!(B))]])
            .build()
            .await;
        let mut request = vial(VialCommand::GetEncoder);
        request[2..4].copy_from_slice(&[0, 99]);
        keyboard.host_exchange(request, [0; REPORT]);
        keyboard.host_exchange(dynamic(VialDynamic::Unhandled, 0), [0; REPORT]);
        keyboard.run().await;
    });
}

#[test]
fn combo_and_behavior_writes_change_the_chord() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[k!(A), k!(B)]]]).build().await;
        keyboard.set_combo(0, [k!(A), k!(B)], k!(C));
        keyboard.set_behavior(SettingKey::ComboTimeout, 80);
        keyboard
            .press(0, 0)
            .expect_no_report(60)
            .expect_keys([HidKeyCode::A])
            .release(0, 0)
            .expect_keys([])
            .delay(20)
            .press(0, 0)
            .delay(10)
            .press(0, 1)
            .expect_keys([HidKeyCode::C])
            .release(0, 0)
            .release(0, 1)
            .expect_keys([])
            .run()
            .await;
    });
}

#[test]
fn tap_capslock_interval_reads_back_its_own_value() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[k!(A)]]]).build().await;
        keyboard.set_behavior(SettingKey::TapInterval, 180);
        keyboard.set_behavior(SettingKey::TapCapslockInterval, 240);
        let mut request = vial(VialCommand::GetBehaviorSetting);
        request[2..4].copy_from_slice(&(SettingKey::TapCapslockInterval as u16).to_le_bytes());
        let mut reply = [0xFF; REPORT];
        reply[0] = 0;
        reply[1..3].copy_from_slice(&240u16.to_le_bytes());
        keyboard.host_exchange(request, reply);
        keyboard.run().await;
    });
}

#[test]
fn morse_write_changes_the_tap() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[rmk::td!(0)]]]).build().await;
        let mut request = dynamic(VialDynamic::DynamicVialMorseSet, 0);
        for (idx, action) in [k!(A), k!(B), k!(C), k!(D)].into_iter().enumerate() {
            let start = 4 + idx * 2;
            request[start..start + 2].copy_from_slice(&to_via_keycode(action).to_le_bytes());
        }
        request[12..14].copy_from_slice(&80u16.to_le_bytes());
        keyboard.echo_with_status(request);
        keyboard
            .delay(150)
            .tap(0, 0, 20)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .run()
            .await;
    });
}

/// Vial's `OSM(LShift)` and `OSL(1)`.
const OSM_LSHIFT: u16 = 0x52A2;
const OSL1: u16 = 0x5281;
const LSHIFT: u8 = 0x02;

/// Tap-dance slots in Vial's order.
const TAP: usize = 0;
const HOLD: usize = 1;
const DOUBLE_TAP: usize = 2;
const HOLD_AFTER_TAP: usize = 3;

fn morse_set_packet(keycodes: [u16; 4], timeout_ms: u16) -> [u8; REPORT] {
    let mut request = dynamic(VialDynamic::DynamicVialMorseSet, 0);
    for (idx, keycode) in keycodes.into_iter().enumerate() {
        let start = 4 + idx * 2;
        request[start..start + 2].copy_from_slice(&keycode.to_le_bytes());
    }
    request[12..14].copy_from_slice(&timeout_ms.to_le_bytes());
    request
}

fn morse_get_reply(keycodes: [u16; 4], timeout_ms: u16) -> [u8; REPORT] {
    let mut reply = dynamic(VialDynamic::DynamicVialMorseGet, 0);
    reply[0] = 0;
    for (idx, keycode) in keycodes.into_iter().enumerate() {
        let start = 1 + idx * 2;
        reply[start..start + 2].copy_from_slice(&keycode.to_le_bytes());
    }
    reply[9..11].copy_from_slice(&timeout_ms.to_le_bytes());
    reply
}

/// OSM and OSL written into any tap-dance slot read back as the same keycodes.
#[test]
fn morse_one_shot_round_trips_in_every_slot() {
    test_block_on(async {
        let mut keyboard = SimKeyboard::builder([[[rmk::td!(0)]]]).build().await;
        for keycodes in [
            [OSM_LSHIFT; 4],
            [OSL1; 4],
            [OSM_LSHIFT, OSL1, OSM_LSHIFT, OSL1],
            [OSL1, OSM_LSHIFT, OSL1, OSM_LSHIFT],
        ] {
            keyboard.echo_with_status(morse_set_packet(keycodes, 80));
            keyboard.host_exchange(
                dynamic(VialDynamic::DynamicVialMorseGet, 0),
                morse_get_reply(keycodes, 80),
            );
        }
        keyboard.run().await;
    });
}

/// `TD(0)` at (0,0) and A at (0,1) on layer 0; B at (0,1) on layer 1. Vial
/// puts `one_shot` into tap-dance `slot` and `Z` into the other three.
async fn one_shot_td_keyboard(slot: usize, one_shot: u16, flash: Option<crate::simulator::Flash>) -> SimKeyboard {
    let builder = SimKeyboard::builder([[[rmk::td!(0), k!(A)]], [[rmk::a!(Transparent), k!(B)]]]);
    let mut keyboard = match flash {
        #[cfg(feature = "storage")]
        Some(flash) => builder.build_with_flash(flash).await,
        _ => builder.build().await,
    };
    let mut keycodes = [to_via_keycode(k!(Z)); 4];
    keycodes[slot] = one_shot;
    keyboard.echo_with_status(morse_set_packet(keycodes, 80));
    keyboard
}

/// Perform the tap-dance gesture for `slot` on the key at (0,0), then wait for it to resolve.
fn td_gesture(keyboard: &mut SimKeyboard, slot: usize) -> &mut SimKeyboard {
    match slot {
        TAP => keyboard.tap(0, 0, 20),
        HOLD => keyboard.press(0, 0),
        DOUBLE_TAP => keyboard.tap(0, 0, 20).tap(0, 0, 20),
        _ => keyboard.tap(0, 0, 20).press(0, 0),
    }
    .delay(150)
}

/// The one-shot a slot performs outlives the key's release: the next key gets the
/// effect and consumes it, so the key after that is plain.
async fn latch_survives_release(slot: usize, one_shot: u16) {
    let mut keyboard = one_shot_td_keyboard(slot, one_shot, None).await;
    td_gesture(&mut keyboard, slot);
    if slot == HOLD || slot == HOLD_AFTER_TAP {
        keyboard.release(0, 0).delay(50);
    }
    keyboard.tap(0, 1, 20);
    if one_shot == OSM_LSHIFT {
        keyboard.expect_keys_with_mods(LSHIFT, [HidKeyCode::A]);
    } else {
        keyboard.expect_keys([HidKeyCode::B]);
    }
    keyboard
        .expect_keys([])
        .tap(0, 1, 20)
        .expect_keys([HidKeyCode::A])
        .expect_keys([])
        .run()
        .await;
}

/// A key pressed while the hold slot's key is down gets the effect, which ends
/// with the release: no latch is left behind.
async fn effect_ends_with_the_release(slot: usize, one_shot: u16) {
    let mut keyboard = one_shot_td_keyboard(slot, one_shot, None).await;
    td_gesture(&mut keyboard, slot).tap(0, 1, 20);
    if one_shot == OSM_LSHIFT {
        keyboard
            .expect_keys_with_mods(LSHIFT, [HidKeyCode::A])
            .expect_keys_with_mods(LSHIFT, [])
            .release(0, 0)
            .expect_keys([]);
    } else {
        keyboard.expect_keys([HidKeyCode::B]).expect_keys([]).release(0, 0);
    }
    keyboard
        .delay(50)
        .tap(0, 1, 20)
        .expect_keys([HidKeyCode::A])
        .expect_keys([])
        .run()
        .await;
}

macro_rules! one_shot_slot_tests {
    ($($name:ident: $slot:expr,)*) => {
        mod one_shot_slot {
            use super::*;
            $(
                mod $name {
                    use super::*;

                    #[test]
                    fn osm_latches_past_the_release() {
                        test_block_on(latch_survives_release($slot, OSM_LSHIFT));
                    }

                    #[test]
                    fn osl_latches_past_the_release() {
                        test_block_on(latch_survives_release($slot, OSL1));
                    }
                }
            )*
        }
    };
}

one_shot_slot_tests! {
    tap: TAP,
    hold: HOLD,
    double_tap: DOUBLE_TAP,
    hold_after_tap: HOLD_AFTER_TAP,
}

#[test]
fn hold_slot_osm_ends_with_the_release_when_another_key_is_pressed() {
    test_block_on(effect_ends_with_the_release(HOLD, OSM_LSHIFT));
}

#[test]
fn hold_slot_osl_ends_with_the_release_when_another_key_is_pressed() {
    test_block_on(effect_ends_with_the_release(HOLD, OSL1));
}

#[test]
fn hold_after_tap_slot_osm_ends_with_the_release_when_another_key_is_pressed() {
    test_block_on(effect_ends_with_the_release(HOLD_AFTER_TAP, OSM_LSHIFT));
}

#[test]
fn hold_after_tap_slot_osl_ends_with_the_release_when_another_key_is_pressed() {
    test_block_on(effect_ends_with_the_release(HOLD_AFTER_TAP, OSL1));
}

/// A one-shot written into a tap-dance slot survives a restart.
#[cfg(feature = "storage")]
#[test]
fn morse_one_shot_survives_restart() {
    test_block_on(async {
        for (slot, one_shot) in [(TAP, OSM_LSHIFT), (HOLD, OSL1)] {
            let flash = crate::simulator::Flash::new();
            {
                let mut keyboard = one_shot_td_keyboard(slot, one_shot, Some(flash.clone())).await;
                keyboard.run().await;
            }
            let mut keyboard = SimKeyboard::builder([[[rmk::td!(0), k!(A)]], [[rmk::a!(Transparent), k!(B)]]])
                .build_with_flash(flash)
                .await;
            let mut keycodes = [to_via_keycode(k!(Z)); 4];
            keycodes[slot] = one_shot;
            keyboard.host_exchange(
                dynamic(VialDynamic::DynamicVialMorseGet, 0),
                morse_get_reply(keycodes, 80),
            );
            td_gesture(&mut keyboard, slot);
            if slot == HOLD {
                keyboard.release(0, 0).delay(50);
            }
            if one_shot == OSM_LSHIFT {
                keyboard.tap(0, 1, 20).expect_keys_with_mods(LSHIFT, [HidKeyCode::A]);
            } else {
                keyboard.tap(0, 1, 20).expect_keys([HidKeyCode::B]);
            }
            keyboard.expect_keys([]).run().await;
        }
    });
}

/// Macro 0 is `tap A`, a pause Vial cannot spell, then `tap B`; macro 1 types `hi`.
const MACROS: &[&[MacroOp]] = &[
    &[
        MacroOp::Tap(Action::Key(KeyCode::Hid(HidKeyCode::A))),
        MacroOp::PauseForRelease,
        MacroOp::Tap(Action::Key(KeyCode::Hid(HidKeyCode::B))),
    ],
    &text!("hi"),
];

/// A two-key keyboard, `MACRO(0)` and `MACRO(1)`, with [`MACROS`] compiled in.
fn macro_keyboard() -> crate::simulator::SimKeyboardBuilder<1, 2, 1, 0> {
    SimKeyboard::builder([[[macros!(0), macros!(1)]]]).behavior_config(BehaviorConfig {
        keyboard_macros: MACROS,
        ..Default::default()
    })
}

/// A `DynamicKeymapMacroGetBuffer`/`SetBuffer` report for `size` bytes at `offset`.
fn macro_buffer(cmd: ViaCommand, offset: u16, payload: &[u8]) -> [u8; REPORT] {
    let mut request = via(cmd);
    request[1..3].copy_from_slice(&offset.to_be_bytes());
    request[3] = payload.len() as u8;
    request[4..4 + payload.len()].copy_from_slice(payload);
    request
}

/// vial-gui asks the buffer size, then reads the buffer in Vial's own encoding:
/// every macro rendered and `0x00`-terminated, an op Vial cannot spell left
/// out, the rest zero.
#[test]
fn macro_buffer_renders_the_macros() {
    test_block_on(async {
        let mut keyboard = macro_keyboard().build().await;
        let mut size = via(ViaCommand::DynamicKeymapMacroGetBufferSize);
        size[1..3].copy_from_slice(&(MACRO_SPACE_SIZE as u16).to_be_bytes());
        keyboard.host_exchange(via(ViaCommand::DynamicKeymapMacroGetBufferSize), size);
        let request = macro_buffer(ViaCommand::DynamicKeymapMacroGetBuffer, 0, &[0; 28]);
        let reply = macro_buffer(
            ViaCommand::DynamicKeymapMacroGetBuffer,
            0,
            &[
                0x01, 0x01, 0x04, 0x01, 0x01, 0x05, 0x00, // tap A, tap B: the pause left out
                b'h', b'i', 0x00, // hi
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        );
        keyboard.host_exchange(request, reply);
        keyboard.run().await;
    });
}

/// Save `data` from offset 0 in 28-byte packets, the way vial-gui does.
fn save_macro_buffer(keyboard: &mut SimKeyboard, data: &[u8]) {
    for (i, chunk) in data.chunks(28).enumerate() {
        keyboard.echo(macro_buffer(
            ViaCommand::DynamicKeymapMacroSetBuffer,
            i as u16 * 28,
            chunk,
        ));
    }
}

/// A slot Vial changed plays what Vial saved, storage or not: slot 0 becomes
/// `tap C` without a pause, so the release does nothing.
#[test]
fn a_changed_slot_plays_what_vial_saved() {
    test_block_on(async {
        let mut keyboard = macro_keyboard().build().await;
        let mut data = vec![0x01, 0x01, 0x06, 0x00, b'h', b'i', 0x00];
        data.resize(data.len() + MAX_MACROS - 2, 0);
        save_macro_buffer(&mut keyboard, &data);
        keyboard
            .press(0, 0)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .release(0, 0)
            .expect_no_report(50)
            .run()
            .await;
    });
}

/// A macro index past the slots plays nothing, even when a shorter save left
/// the longer one's tail behind in the buffer.
#[test]
fn a_macro_past_the_slots_plays_nothing() {
    test_block_on(async {
        let past = KeyAction::Single(Action::TriggerMacro(MAX_MACROS as u8));
        let mut keyboard = SimKeyboard::builder([[[k!(A), past]]]).build().await;
        let mut long = vec![b'a'; 64];
        long.resize(long.len() + MAX_MACROS, 0);
        save_macro_buffer(&mut keyboard, &long);
        let mut short = vec![b'b'];
        short.resize(short.len() + MAX_MACROS, 0);
        save_macro_buffer(&mut keyboard, &short);
        keyboard.tap(0, 1, 10).expect_no_report(200).run().await;
    });
}

/// Slot 0 saved from Vial with `ops`, behind `MACRO(0)` at (0,0), A at (0,1) and
/// B at (0,2); layer 1 has C at (0,1).
async fn one_shot_macro_keyboard(ops: &[u8]) -> SimKeyboard {
    let mut keyboard = SimKeyboard::builder([
        [[macros!(0), k!(A), k!(B)]],
        [[rmk::a!(Transparent), k!(C), rmk::a!(Transparent)]],
    ])
    .behavior_config(BehaviorConfig {
        keyboard_macros: MACROS,
        ..Default::default()
    })
    .build()
    .await;
    let mut data = ops.to_vec();
    data.push(0);
    data.resize(data.len() + MAX_MACROS, 0);
    save_macro_buffer(&mut keyboard, &data);
    keyboard
}

/// `01 05|06|07 lo hi`: Vial's wide tap, down and up.
fn wide(op: u8, keycode: u16) -> [u8; 4] {
    let [lo, hi] = keycode.to_le_bytes();
    [0x01, op, lo, hi]
}

/// A tapped OSM in a Vial macro modifies the next key only.
#[test]
fn macro_tapped_osm_modifies_the_next_key() {
    test_block_on(async {
        let mut keyboard = one_shot_macro_keyboard(&wide(0x05, OSM_LSHIFT)).await;
        keyboard
            .tap(0, 0, 10)
            .delay(100)
            .tap(0, 1, 20)
            .expect_keys_with_mods(LSHIFT, [HidKeyCode::A])
            .expect_keys([])
            .tap(0, 2, 20)
            .expect_keys([HidKeyCode::B])
            .expect_keys([])
            .run()
            .await;
    });
}

/// A tapped OSL in a Vial macro puts the next key on that layer only.
#[test]
fn macro_tapped_osl_affects_the_next_key() {
    test_block_on(async {
        let mut keyboard = one_shot_macro_keyboard(&wide(0x05, OSL1)).await;
        keyboard
            .tap(0, 0, 10)
            .delay(100)
            .tap(0, 1, 20)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .tap(0, 1, 20)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .run()
            .await;
    });
}

/// `down OSM, tap A, up OSM`: the held OSM modifies the macro's A, and
/// releasing it leaves nothing latched for the next key.
#[test]
fn macro_held_osm_modifies_only_the_key_inside() {
    test_block_on(async {
        let mut ops = wide(0x06, OSM_LSHIFT).to_vec();
        ops.extend_from_slice(&[0x01, 0x01, 0x04]);
        ops.extend_from_slice(&wide(0x07, OSM_LSHIFT));
        let mut keyboard = one_shot_macro_keyboard(&ops).await;
        keyboard
            .tap(0, 0, 10)
            .delay(100)
            .tap(0, 2, 20)
            .expect_keys_with_mods(LSHIFT, [HidKeyCode::A])
            .expect_keys_with_mods(LSHIFT, [])
            .expect_keys([])
            .expect_keys([HidKeyCode::B])
            .expect_keys([])
            .run()
            .await;
    });
}

/// `down OSL, delay 300 ms (`01 04 46 02`), up OSL`: a key pressed during the delay is on the
/// layer, and the layer ends with the macro's release, so the next key is plain.
#[test]
fn macro_held_osl_ends_with_the_macro() {
    test_block_on(async {
        let mut ops = wide(0x06, OSL1).to_vec();
        ops.extend_from_slice(&[0x01, 0x04, 46, 2]);
        ops.extend_from_slice(&wide(0x07, OSL1));
        let mut keyboard = one_shot_macro_keyboard(&ops).await;
        keyboard
            .tap(0, 0, 10)
            .delay(50)
            .tap(0, 1, 20)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .delay(400)
            .tap(0, 1, 20)
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .run()
            .await;
    });
}

/// Save [`MACROS`] the way vial-gui does, with slot 1 changed to `yo`: every
/// macro from offset 0, each `0x00`-terminated, without padding, the last
/// packet sent twice when `resend_last`. The packets are 8 bytes rather than
/// vial-gui's 28 so that the resent one lands past offset 0.
#[cfg(feature = "storage")]
async fn save_from_vial_gui(resend_last: bool) -> (SimKeyboard, crate::simulator::Flash) {
    let flash = crate::simulator::Flash::new();
    let mut keyboard = macro_keyboard().build_with_flash(flash.clone()).await;
    // Slot 0 is sent back as read, slot 1 becomes `yo`, the rest are empty.
    let mut data = vec![0x01, 0x01, 0x04, 0x01, 0x01, 0x05, 0x00, b'y', b'o', 0x00];
    data.resize(data.len() + MAX_MACROS - 2, 0);
    let packets: Vec<_> = data
        .chunks(8)
        .enumerate()
        .map(|(i, chunk)| macro_buffer(ViaCommand::DynamicKeymapMacroSetBuffer, i as u16 * 8, chunk))
        .collect();
    for packet in &packets {
        keyboard.echo(*packet);
    }
    if resend_last {
        keyboard.echo(packets[1]);
    }
    keyboard.run().await;
    (keyboard, flash)
}

/// A resent packet writes nothing. The slot Vial sent back as read keeps its
/// default, pause included, and the saved macro survives a restart.
#[cfg(feature = "storage")]
#[test]
fn macro_save_from_vial_gui_writes_only_what_changed() {
    test_block_on(async {
        let (_, resent) = save_from_vial_gui(true).await;
        // Scoped so the first keyboard's event subscription ends before the restart.
        let flash = {
            let (mut keyboard, flash) = save_from_vial_gui(false).await;
            let first_save = flash.writes();
            assert_eq!(resent.writes(), first_save, "a resent packet writes nothing");
            // Slot 1 becomes `ya`.
            keyboard.echo(macro_buffer(ViaCommand::DynamicKeymapMacroSetBuffer, 8, b"a"));
            keyboard.run().await;
            keyboard
                .press(0, 0)
                .expect_keys([HidKeyCode::A])
                .expect_keys([])
                .release(0, 0)
                .expect_keys([HidKeyCode::B])
                .expect_keys([])
                .tap(0, 1, 10)
                .expect_keys([HidKeyCode::Y])
                .expect_keys([])
                .expect_keys([HidKeyCode::A])
                .expect_keys([])
                .expect_keys([])
                .run()
                .await;
            flash
        };
        let mut keyboard = macro_keyboard().build_with_flash(flash).await;
        keyboard
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::Y])
            .expect_keys([])
            .expect_keys([HidKeyCode::A])
            .expect_keys([])
            .expect_keys([])
            .run()
            .await;
    });
}

/// The first save writes only the chunks with data, like any later change: a
/// chunk flash lacks boots as zeros, so the empty rest of the buffer needs no write.
#[cfg(feature = "storage")]
#[test]
fn a_save_writes_only_the_chunks_with_data() {
    test_block_on(async {
        let flash = crate::simulator::Flash::new();
        let mut keyboard = macro_keyboard().build_with_flash(flash.clone()).await;
        keyboard.run().await;
        let mut writes = Vec::new();
        // Slot 1's `hi` becomes `ho`, then `yo`: a byte of the first chunk each time.
        for (offset, byte) in [(8, b'o'), (7, b'y')] {
            let before = flash.writes();
            keyboard.echo(macro_buffer(ViaCommand::DynamicKeymapMacroSetBuffer, offset, &[byte]));
            keyboard.run().await;
            writes.push(flash.writes() - before);
        }
        assert!(writes[0] > 0);
        assert_eq!(writes[0], writes[1], "the first save writes one chunk, like the next");
    });
}

/// A reset empties every macro and writes the buffer, so a second reset has
/// nothing left to write.
#[cfg(feature = "storage")]
#[test]
fn macro_reset_clears_the_macros() {
    test_block_on(async {
        let flash = crate::simulator::Flash::new();
        let mut keyboard = macro_keyboard().build_with_flash(flash.clone()).await;
        keyboard.echo(via(ViaCommand::DynamicKeymapMacroReset));
        keyboard.tap(0, 0, 10).expect_no_report(50).run().await;
        let cleared = flash.writes();
        assert!(cleared > 0, "the two macros are cleared");
        keyboard.echo(via(ViaCommand::DynamicKeymapMacroReset));
        keyboard.run().await;
        assert_eq!(flash.writes(), cleared, "nothing left to clear");
    });
}

/// vial-gui lets a save spend the whole buffer but one byte a macro, and one
/// macro that long is kept whole.
#[cfg(feature = "storage")]
#[test]
fn the_longest_macro_vial_can_save_is_kept() {
    const TEXT: usize = MACRO_SPACE_SIZE - MAX_MACROS;
    test_block_on(async {
        let flash = crate::simulator::Flash::new();
        let mut keyboard = macro_keyboard().build_with_flash(flash).await;
        let mut data = vec![b'a'; TEXT];
        data.resize(MACRO_SPACE_SIZE, 0);
        save_macro_buffer(&mut keyboard, &data);
        keyboard.tap(0, 0, 10);
        for _ in 0..TEXT {
            keyboard.expect_keys([HidKeyCode::A]).expect_keys([]);
        }
        keyboard.expect_keys([]).run().await;
    });
}

#[cfg(feature = "storage")]
#[test]
fn behavior_write_survives_restart() {
    test_block_on(async {
        let flash = crate::simulator::Flash::new();
        {
            let mut keyboard = SimKeyboard::builder([[[k!(A), k!(B)]]])
                .build_with_flash(flash.clone())
                .await;
            keyboard.set_behavior(SettingKey::ComboTimeout, 80);
            keyboard.set_combo(0, [k!(A), k!(B)], k!(C));
            keyboard.run().await;
        }
        let mut keyboard = SimKeyboard::builder([[[k!(A), k!(B)]]]).build_with_flash(flash).await;
        keyboard
            .press(0, 0)
            .expect_no_report(60)
            .expect_keys([HidKeyCode::A])
            .release(0, 0)
            .expect_keys([])
            .run()
            .await;
    });
}

/// QMK's `TT(1)`, as Vial sends it.
const TT1: u16 = 0x52C1;

/// `TT(1)` at (0,0) after Vial writes it, B at (0,1) with C on layer 1.
async fn tt_keyboard() -> SimKeyboard {
    let mut keyboard = SimKeyboard::builder([[[k!(A), k!(B)]], [[rmk::a!(Transparent), k!(C)]]])
        .build()
        .await;
    let mut request = via(ViaCommand::DynamicKeymapSetKeyCode);
    request[1..4].copy_from_slice(&[0, 0, 0]);
    request[4..6].copy_from_slice(&TT1.to_be_bytes());
    keyboard.echo(request);
    keyboard
}

/// The exchange `elimkeys-tt-repro.py` makes: write `TT(1)`, read it back.
#[test]
fn tt_write_reads_back_as_tt() {
    test_block_on(async {
        let mut keyboard = tt_keyboard().await;
        let mut request = via(ViaCommand::DynamicKeymapGetKeyCode);
        request[1..4].copy_from_slice(&[0, 0, 0]);
        let mut reply = request;
        reply[4..6].copy_from_slice(&TT1.to_be_bytes());
        keyboard.host_exchange(request, reply);
        keyboard.run().await;
    });
}

/// A tap toggles layer 1 on, a second tap toggles it off.
#[test]
fn tt_tap_toggles_the_layer() {
    test_block_on(async {
        let mut keyboard = tt_keyboard().await;
        keyboard
            .tap(0, 0, 10)
            .delay(300)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .tap(0, 0, 10)
            .delay(300)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::B])
            .expect_keys([])
            .run()
            .await;
    });
}

/// A hold turns layer 1 on only while held.
#[test]
fn tt_hold_is_momentary() {
    test_block_on(async {
        let mut keyboard = tt_keyboard().await;
        keyboard
            .press(0, 0)
            .delay(300)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .release(0, 0)
            .delay(50)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::B])
            .expect_keys([])
            .run()
            .await;
    });
}

/// `PDF(1)` is saved even when `DF(1)` already made layer 1 the default.
#[cfg(feature = "storage")]
#[test]
fn pdf_persists_a_layer_df_already_selected() {
    test_block_on(async {
        let keymap = [
            [[rmk::df!(1), rmk::a!(No), k!(A)]],
            [[rmk::a!(No), rmk::pdf!(1), k!(B)]],
        ];
        let flash = crate::simulator::Flash::new();
        {
            let mut keyboard = SimKeyboard::builder(keymap).build_with_flash(flash.clone()).await;
            keyboard.tap(0, 0, 10).tap(0, 1, 10).run().await;
        }
        let mut keyboard = SimKeyboard::builder(keymap).build_with_flash(flash).await;
        keyboard
            .tap(0, 2, 10)
            .expect_keys([HidKeyCode::B])
            .expect_keys([])
            .run()
            .await;
    });
}

/// `TT(1)` written over Vial is still `TT(1)` after a restart.
#[cfg(feature = "storage")]
#[test]
fn tt_write_survives_restart() {
    test_block_on(async {
        let keymap = [[[k!(A), k!(B)]], [[rmk::a!(Transparent), k!(C)]]];
        let flash = crate::simulator::Flash::new();
        {
            let mut keyboard = SimKeyboard::builder(keymap).build_with_flash(flash.clone()).await;
            let mut request = via(ViaCommand::DynamicKeymapSetKeyCode);
            request[1..4].copy_from_slice(&[0, 0, 0]);
            request[4..6].copy_from_slice(&TT1.to_be_bytes());
            keyboard.echo(request);
            keyboard.run().await;
        }
        let mut keyboard = SimKeyboard::builder(keymap).build_with_flash(flash).await;
        let mut request = via(ViaCommand::DynamicKeymapGetKeyCode);
        request[1..4].copy_from_slice(&[0, 0, 0]);
        let mut reply = request;
        reply[4..6].copy_from_slice(&TT1.to_be_bytes());
        keyboard.host_exchange(request, reply);
        keyboard
            .tap(0, 0, 10)
            .delay(300)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .run()
            .await;
    });
}

#[test]
fn high_layer_momentary_write_activates_the_requested_layer() {
    test_block_on(async {
        let mut keymap = [[[rmk::a!(Transparent), k!(B)]]; 32];
        keymap[16][0][1] = k!(C);
        let mut keyboard = SimKeyboard::builder(keymap).build().await;
        let mut request = via(ViaCommand::DynamicKeymapSetKeyCode);
        request[4..6].copy_from_slice(&0x5230u16.to_be_bytes()); // MO(16)
        keyboard.echo(request);
        keyboard
            .press(0, 0)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::C])
            .expect_keys([])
            .release(0, 0)
            .tap(0, 1, 10)
            .expect_keys([HidKeyCode::B])
            .expect_keys([]);
        request[0] = ViaCommand::DynamicKeymapGetKeyCode as u8;
        keyboard.echo(request);
        keyboard.run().await;
    });
}
