//! Rynk test support: shared serde-test helpers for the submodules, plus
//! the cross-module wire-format tests.
//!
//! Schema drift detection across two golden files: `wire_values.snap` holds
//! one postcard-encoded exemplar per wire type; `wire_frames.snap` holds one
//! full frame (header + payload) per protocol message. Any field reorder /
//! type change / variant renumber / CMD renumber flips the bytes and fails
//! CI. If the change is intentional, bump `ProtocolVersion::CURRENT` and
//! regenerate the snapshots.

extern crate alloc;

use alloc::vec;

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};

use super::*;
use crate::action::{Action, EncoderAction, KeyAction, KeyboardAction, LightAction};
use crate::auto_mouse_layer::AutoMouseLayer;
use crate::battery::{BatteryStatus, ChargeState};
use crate::ble::{BleState, BleStatus};
use crate::combo::Combo;
use crate::connection::{ConnectionStatus, ConnectionType, UsbState};
use crate::fork::{Fork, StateBits};
use crate::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
use crate::key_position::KeyPos;
use crate::keyboard_macros::{Macro, MacroOp};
use crate::keycode::{ConsumerKey, HidKeyCode, KeyCode, SpecialKey, SystemControlKey};
use crate::led_indicator::LedIndicator;
use crate::modifier::ModifierCombination;
use crate::morse::{Morse, MorseMode, MorseProfile, TAP};
use crate::mouse_button::MouseButtons;
use crate::sleep::SleepState;
use crate::sticky::{STICKY_PROFILE_DEFAULT, StickyOnKeyReleaseMode, StickyProfile, StickyReleaseConditions};

/// Buffer size used by round-trip / max-size helpers.
///
/// Sized at twice the type's declared `POSTCARD_MAX_SIZE` plus a small
/// fixed slack so that:
/// - under feature configurations with a large `MAX_BULK_ITEMS`, max-capacity
///   bulk payloads still fit comfortably;
/// - an under-counted manual `MaxSize` impl produces a clear assertion
///   failure in `assert_max_size_bound` instead of a `SerializeBufferFull`
///   panic.
fn buffer_capacity<T: MaxSize>() -> usize {
    T::POSTCARD_MAX_SIZE.saturating_mul(2).saturating_add(64)
}

/// Postcard round-trip helper used by every submodule's tests.
pub fn round_trip<T>(val: &T) -> T
where
    T: Serialize + for<'de> Deserialize<'de> + PartialEq + core::fmt::Debug + MaxSize,
{
    let mut buf = vec![0u8; buffer_capacity::<T>()];
    let bytes = postcard::to_slice(val, &mut buf).expect("serialize");
    let decoded: T = postcard::from_bytes(bytes).expect("deserialize");
    assert_eq!(&decoded, val);
    decoded
}

/// Assert that `val` serializes within its declared `POSTCARD_MAX_SIZE`.
/// Use alongside `round_trip` in max-capacity tests to catch
/// under-counted manual `MaxSize` impls.
pub fn assert_max_size_bound<T>(val: &T)
where
    T: Serialize + MaxSize,
{
    let mut buf = vec![0u8; buffer_capacity::<T>()];
    let bytes = postcard::to_slice(val, &mut buf).expect("serialize");
    assert!(
        bytes.len() <= T::POSTCARD_MAX_SIZE,
        "{} encoded to {} bytes but POSTCARD_MAX_SIZE = {}",
        core::any::type_name::<T>(),
        bytes.len(),
        T::POSTCARD_MAX_SIZE,
    );
}

mod snapshot {
    extern crate alloc;
    extern crate std;

    use alloc::format;
    use alloc::string::String;
    use alloc::vec::Vec;
    use std::path::PathBuf;
    use std::{env, fs};

    /// Format a byte slice as lowercase, space-separated hex.
    pub fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 3);
        for (i, b) in bytes.iter().enumerate() {
            if i > 0 {
                s.push(' ');
            }
            s.push_str(&format!("{:02x}", b));
        }
        s
    }

    /// Build the snapshot text for a list of (label, encoded bytes) pairs.
    /// `title` heads the file and `blurb` (already `#`-prefixed lines) describes
    /// its entries; `test_filter` names the test in the regenerate hint.
    pub fn format_value_snapshot(
        rel_path: &str,
        title: &str,
        blurb: &str,
        test_filter: &str,
        entries: &[(&str, &[u8])],
    ) -> String {
        let mut sorted: Vec<&(&str, &[u8])> = entries.iter().collect();
        sorted.sort_by_key(|(label, _)| *label);

        let label_width = sorted.iter().map(|(l, _)| l.len()).max().unwrap_or(0);

        let mut out = String::new();
        out.push_str(&format!(
            "# {title} — DO NOT edit by hand.\n\
             # File: {rel_path}\n\
             {blurb}\n\
             #   UPDATE_SNAPSHOTS=1 cargo test -p rmk-types --features host {test_filter}\n\
             # Format: <label>  <hex bytes>\n\
             \n",
        ));
        for (label, bytes) in sorted {
            out.push_str(&format!("{:width$}  {}\n", label, hex(bytes), width = label_width));
        }
        out
    }

    /// Compare actual snapshot text against the on-disk file.
    /// When `UPDATE_SNAPSHOTS` is set, write the file instead.
    pub fn assert_snapshot(rel_path: &str, actual: String) {
        assert_snapshot_at(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("src/protocol/rynk")
                .join(rel_path),
            actual,
        );
    }

    /// [`assert_snapshot`] for a generated file at an arbitrary path (e.g. the
    /// protocol reference under `docs/`).
    pub fn assert_snapshot_at(path: PathBuf, actual: String) {
        if env::var_os("UPDATE_SNAPSHOTS").is_some() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .unwrap_or_else(|e| panic!("create snapshot dir {}: {}", parent.display(), e));
            }
            fs::write(&path, &actual).unwrap_or_else(|e| panic!("write snapshot {}: {}", path.display(), e));
            return;
        }

        let expected = fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "missing snapshot {} ({}). Run with UPDATE_SNAPSHOTS=1 to create.",
                path.display(),
                e,
            )
        });

        if expected != actual {
            panic!(
                "snapshot mismatch: {}\n\
                 --- expected ---\n{}\
                 --- actual ---\n{}\
                 If intentional, regenerate with UPDATE_SNAPSHOTS=1 and bump ProtocolVersion::CURRENT.",
                path.display(),
                expected,
                actual,
            );
        }
    }
}

#[test]
fn round_trip_rynk_error_and_result() {
    round_trip(&RynkError::Malformed);
    round_trip(&RynkError::NotReady);
    round_trip(&RynkError::StorageFault);
    round_trip(&RynkError::Internal);
    round_trip(&RynkError::Unimplemented);
    round_trip(&RynkError::Invalid);
    round_trip(&RynkError::UnknownCmd);
    round_trip(&RynkError::Locked);
    round_trip(&RynkError::Busy);
    let ok: Result<(), RynkError> = Ok(());
    let err: Result<(), RynkError> = Err(RynkError::StorageFault);
    let _ = round_trip(&ok);
    let _ = round_trip(&err);
}

fn encode<T: serde::Serialize>(val: &T) -> alloc::vec::Vec<u8> {
    let mut buf = [0u8; 256];
    let bytes = postcard::to_slice(val, &mut buf).expect("encode");
    bytes.to_vec()
}

/// Frames are frozen only on `host`; see [`wire_frames_locked`].
#[cfg(feature = "host")]
fn encode_frame<T: serde::Serialize>(cmd: Cmd, seq: u8, val: &T) -> alloc::vec::Vec<u8> {
    let mut buf = [0u8; 256];
    let n = super::message::encode_frame(&mut buf, RynkHeader { cmd, seq }, val).expect("frame");
    buf[..n].to_vec()
}

/// Composite wire exemplars shared by both the type and frame snapshots, so
/// a combo / fork / morse / capabilities value encodes to the same bytes in
/// both files. Distinct, ascending per-field values let a field reorder flip
/// the bytes.
struct Exemplars {
    matrix: MatrixState,
    capabilities: DeviceCapabilities,
    device_info: DeviceInfo,
    behavior: BehaviorConfig,
    sticky_profile: StickyProfile,
    auto_mouse_layer: AutoMouseLayer,
    connection: ConnectionStatus,
    state_bits: StateBits,
    combo: Combo,
    fork: Fork,
    morse: Morse,
    macro_ops: Macro,
    encoder: EncoderAction,
    battery: BatteryStatus,
    layout: LayoutChunk,
}

fn exemplars() -> Exemplars {
    let mut bitmap: heapless::Vec<u8, MATRIX_BITMAP_SIZE> = heapless::Vec::new();
    bitmap.extend_from_slice(&[0x05, 0x00, 0x20]).unwrap();
    let matrix = MatrixState { pressed_bitmap: bitmap };

    // Distinct ascending per-field values so a field reorder flips bytes.
    let capabilities = DeviceCapabilities {
        num_layers: 1,
        num_rows: 2,
        num_cols: 3,
        num_encoders: 4,
        max_combos: 5,
        max_combo_keys: 6,
        max_macros: 7,
        macro_space_size: 8,
        macros_writable: true,
        max_morses: 9,
        max_patterns_per_key: 10,
        max_forks: 11,
        max_sticky_profiles: 12,
        max_key_group_items: 13,
        key_group_pool_size: 14,
        num_auto_mouse_layers: 15,
        storage_enabled: true,
        lighting_enabled: false,
        is_split: true,
        num_split_peripherals: 16,
        ble_enabled: false,
        num_ble_profiles: 17,
        max_connections: 18,
        dongle_profile: Some(3),
        max_payload_size: 19,
        max_bulk_keys: 20,
        max_bulk_items: 21,
        bulk_transfer_supported: true,
    };
    // Ascending version/id values; distinct strings so a field swap shows.
    let device_info = DeviceInfo {
        rmk_version: FirmwareVersion {
            major: 1,
            minor: 2,
            patch: 3,
        },
        vendor_id: 4,
        product_id: 5,
        manufacturer: heapless::String::try_from("RMK").unwrap(),
        product_name: heapless::String::try_from("RMK Keyboard").unwrap(),
        serial_number: heapless::String::try_from("rynk:0001").unwrap(),
    };
    // Quick-tap sits in the u64's high bits, so the profile also exercises a
    // long-varint encoding.
    let behavior = BehaviorConfig {
        combo_timeout_ms: 50,
        tap_interval_ms: 70,
        tap_capslock_interval_ms: 80,
        morse_default_profile: MorseProfile::new(Some(true), Some(MorseMode::HoldOnOtherPress), Some(90), Some(100))
            .with_quick_tap_timeout_ms(Some(110)),
        morse_prior_idle_time_ms: 120,
    };
    let sticky_profile = StickyProfile {
        release_on: StickyReleaseConditions {
            key: StickyOnKeyReleaseMode::AfterPress,
            layer_change: true,
        },
        ignore: KeyGroup::from_array(
            BuiltinKeyGroup::MODIFIER | BuiltinKeyGroup::LEFT_HAND,
            [
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab))),
                KeyGroupItem::Pos(KeyPos { row: 1, col: 2 }),
            ],
        ),
        wait_timeout_ms: 500,
        hold_timeout_ms: 250,
    };
    let auto_mouse_layer = AutoMouseLayer {
        device_id: Some(1),
        target_layer: 2,
        timeout_ms: 600,
        threshold: 3,
        deactivate_on_key: true,
        deactivate_except: KeyGroup::from_array(BuiltinKeyGroup::MOUSE, [KeyGroupItem::Pos(KeyPos { row: 4, col: 5 })]),
        reset_timeout_on_key: false,
    };
    let connection = ConnectionStatus {
        usb: UsbState::Configured,
        ble: heapless::Vec::from_slice(&[
            BleStatus {
                state: BleState::Connected,
                bonded: true,
                suspended: false,
            },
            BleStatus {
                state: BleState::Advertising,
                bonded: true,
                suspended: false,
            },
        ])
        .unwrap(),
        selected: 1,
        preferred: ConnectionType::Ble,
    };
    // All three sub-bitfields distinct so a StateBits field swap shows.
    let state_bits = StateBits::new_from(
        ModifierCombination::LCTRL,
        LedIndicator::CAPS_LOCK,
        MouseButtons::BUTTON1,
    );
    let combo = Combo::new(
        [KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A)))],
        KeyAction::Morse(1),
        Some(2),
    );
    let fork = Fork::new(
        KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
        KeyAction::No,
        KeyAction::Morse(2),
        state_bits,
        StateBits::default(),
        ModifierCombination::LSHIFT,
        true,
    );
    // Pins Morse's custom serde shape: (MorseProfile, Vec<(u16, Action)>).
    let mut morse_actions = heapless::LinearMap::new();
    morse_actions
        .insert(TAP, Action::Key(KeyCode::Hid(HidKeyCode::A)))
        .unwrap();
    let morse = Morse {
        profile: MorseProfile::const_default(),
        actions: morse_actions,
    };
    // One op of each shape, so a variant renumber or a field swap shows.
    let macro_ops = Macro::from_slice(&[
        MacroOp::Tap(Action::Key(KeyCode::Hid(HidKeyCode::A))),
        MacroOp::Delay(300),
        MacroOp::Char(b'a'),
        MacroOp::PauseForRelease,
    ])
    .unwrap();
    let encoder = EncoderAction::new(KeyAction::Morse(3), KeyAction::No);
    // A page shorter than the chunk size, with a `total_len` that outgrows it and
    // takes two varint bytes, so swapping the two fields flips the bytes.
    let mut layout_bytes: heapless::Vec<u8, RYNK_BLE_CHUNK_SIZE> = heapless::Vec::new();
    layout_bytes.extend_from_slice(&[0x0a, 0x0b, 0x0c]).unwrap();
    let layout = LayoutChunk {
        total_len: 300,
        bytes: layout_bytes,
    };

    Exemplars {
        matrix,
        capabilities,
        device_info,
        behavior,
        sticky_profile,
        auto_mouse_layer,
        connection,
        state_bits,
        combo,
        fork,
        morse,
        macro_ops,
        encoder,
        battery: BatteryStatus::Available {
            charge_state: ChargeState::Discharging,
            level: Some(85),
        },
        layout,
    }
}

/// Lock down postcard's actual byte encoding for stability-critical
/// values. A diff in this snapshot indicates wire-format drift; if
/// intentional, regenerate the snapshot and bump `ProtocolVersion::CURRENT`.
///
/// One exemplar per Rynk wire type, plus every variant of the positional
/// enums (`KeyAction`, `Action`, and the status enums) so a reordered or
/// inserted variant flips the bytes. Postcard tags enums by declaration
/// order, *not* the `#[repr]` discriminant, so the keycode exemplars also
/// pin variant ordinals. Structs use distinct per-field values so a field
/// swap is caught too. Only feature-independent values belong here: the
/// gated `Action::Steno`, the `bulk` request/response payloads, and
/// `PeripheralStatus` are excluded so every `rynk` feature set yields the
/// same snapshot. Full frames are pinned separately in `wire_frames_locked`.
#[test]
fn wire_values_locked() {
    let ex = exemplars();

    // Values-only exemplars (no frame counterpart).
    let mut unlock_keys = heapless::Vec::new();
    unlock_keys.push((1, 2)).unwrap();
    unlock_keys.push((3, 4)).unwrap();
    let lock_status = LockStatus {
        locked: true,
        unlocking: false,
        remaining_keys: 2,
        key_positions: unlock_keys,
    };
    let profile = MorseProfile::new(None, Some(MorseMode::Normal), Some(200), Some(150));

    let entries: alloc::vec::Vec<(&str, alloc::vec::Vec<u8>)> = alloc::vec![
        // --- Response envelope + connection ---
        ("ConnectionType::Ble", encode(&ConnectionType::Ble)),
        ("ConnectionType::Usb", encode(&ConnectionType::Usb)),
        (
            "Result<(),RynkError>::Err(StorageFault)",
            encode::<Result<(), RynkError>>(&Err(RynkError::StorageFault)),
        ),
        ("Result<(),RynkError>::Ok", encode::<Result<(), RynkError>>(&Ok(()))),
        ("RynkError::Internal", encode(&RynkError::Internal)),
        ("RynkError::Invalid", encode(&RynkError::Invalid)),
        ("RynkError::Locked", encode(&RynkError::Locked)),
        ("RynkError::Malformed", encode(&RynkError::Malformed)),
        ("RynkError::NotReady", encode(&RynkError::NotReady)),
        ("RynkError::StorageFault", encode(&RynkError::StorageFault)),
        ("RynkError::Unimplemented", encode(&RynkError::Unimplemented)),
        ("RynkError::UnknownCmd", encode(&RynkError::UnknownCmd)),
        ("RynkError::Busy", encode(&RynkError::Busy)),
        // --- KeyAction: every variant tag (positional) ---
        ("KeyAction::No", encode(&KeyAction::No)),
        ("KeyAction::Transparent", encode(&KeyAction::Transparent)),
        (
            "KeyAction::Single(Action::Key(Hid(A)))",
            encode(&KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A)))),
        ),
        ("KeyAction::Tap(Action::No)", encode(&KeyAction::Tap(Action::No))),
        (
            "KeyAction::TapHold(Key(A),LayerOn(3))",
            encode(&KeyAction::TapHold(
                Action::Key(KeyCode::Hid(HidKeyCode::A)),
                Action::LayerOn(3),
                u8::MAX,
            )),
        ),
        ("KeyAction::Morse(3)", encode(&KeyAction::Morse(3))),
        (
            "KeyAction::Sticky(Modifier(LAlt),255)",
            encode(&KeyAction::Sticky(
                Action::Modifier(ModifierCombination::LALT),
                crate::sticky::STICKY_PROFILE_DEFAULT,
            )),
        ),
        // --- Action: every feature-independent variant tag (positional) ---
        ("Action::No", encode(&Action::No)),
        ("Action::Key(Hid(A))", encode(&Action::Key(KeyCode::Hid(HidKeyCode::A)))),
        (
            "Action::Modifier(LCtrl)",
            encode(&Action::Modifier(ModifierCombination::LCTRL))
        ),
        (
            "Action::KeyWithModifier(A,LShift)",
            encode(&Action::KeyWithModifier(HidKeyCode::A, ModifierCombination::LSHIFT)),
        ),
        ("Action::LayerOn(1)", encode(&Action::LayerOn(1))),
        (
            "Action::LayerOnWithModifier(2,LCtrl)",
            encode(&Action::LayerOnWithModifier(2, ModifierCombination::LCTRL)),
        ),
        ("Action::LayerOff(3)", encode(&Action::LayerOff(3))),
        ("Action::LayerToggle(4)", encode(&Action::LayerToggle(4))),
        ("Action::DefaultLayer(5)", encode(&Action::DefaultLayer(5))),
        ("Action::LayerToggleOnly(6)", encode(&Action::LayerToggleOnly(6))),
        ("Action::TriLayerLower", encode(&Action::TriLayerLower)),
        ("Action::TriLayerUpper", encode(&Action::TriLayerUpper)),
        ("Action::TriggerMacro(7)", encode(&Action::TriggerMacro(7))),
        ("Action::Light(RgbTog)", encode(&Action::Light(LightAction::RgbTog))),
        (
            "Action::KeyboardControl(Bootloader)",
            encode(&Action::KeyboardControl(KeyboardAction::Bootloader)),
        ),
        (
            "Action::Special(GraveEscape)",
            encode(&Action::Special(SpecialKey::GraveEscape))
        ),
        ("Action::User(9)", encode(&Action::User(9))),
        // --- KeyCode discriminants (postcard tags by ordinal, not repr) ---
        ("KeyCode::Hid(A)", encode(&KeyCode::Hid(HidKeyCode::A))),
        (
            "KeyCode::Consumer(VolumeIncrement)",
            encode(&KeyCode::Consumer(ConsumerKey::VolumeIncrement)),
        ),
        (
            "KeyCode::SystemControl(Sleep)",
            encode(&KeyCode::SystemControl(SystemControlKey::Sleep))
        ),
        // --- Bitfields: pin LSB bit order ---
        (
            "ModifierCombination(LCtrl|RGui)",
            encode(&(ModifierCombination::LCTRL | ModifierCombination::RGUI)),
        ),
        (
            "LedIndicator(Num|Scroll)",
            encode(&(LedIndicator::NUM_LOCK | LedIndicator::SCROLL_LOCK))
        ),
        (
            "MouseButtons(B1|B8)",
            encode(&(MouseButtons::BUTTON1 | MouseButtons::BUTTON8))
        ),
        ("MorseProfile(Normal,200,150)", encode(&profile)),
        // --- Keymap / encoder / behavior config payloads ---
        (
            "KeyPosition{layer:0,row:5,col:13}",
            encode(&KeyPosition {
                layer: 0,
                row: 5,
                col: 13
            })
        ),
        ("EncoderAction{Morse(3),No}", encode(&ex.encoder)),
        ("Combo{[Single(A)],Morse(1),L2}", encode(&ex.combo)),
        ("Fork{Single(A),No,Morse(2)}", encode(&ex.fork)),
        ("StateBits{LCtrl,Caps,B1}", encode(&ex.state_bits)),
        ("Morse{TAP->Key(A)}", encode(&ex.morse)),
        // --- MacroOp: every variant tag (positional) ---
        (
            "MacroOp::Tap(Key(A))",
            encode(&MacroOp::Tap(Action::Key(KeyCode::Hid(HidKeyCode::A))))
        ),
        (
            "MacroOp::Press(LayerOn(1))",
            encode(&MacroOp::Press(Action::LayerOn(1)))
        ),
        (
            "MacroOp::Release(Modifier(LCtrl))",
            encode(&MacroOp::Release(Action::Modifier(ModifierCombination::LCTRL)))
        ),
        ("MacroOp::Delay(300)", encode(&MacroOp::Delay(300))),
        ("MacroOp::Char(a)", encode(&MacroOp::Char(b'a'))),
        ("MacroOp::PauseForRelease", encode(&MacroOp::PauseForRelease)),
        ("Macro{[Tap(A),Delay(300),Char(a),Pause]}", encode(&ex.macro_ops)),
        // --- Status / system responses ---
        ("MatrixState{[0x05,0x00,0x20]}", encode(&ex.matrix)),
        ("DeviceCapabilities{1..21}", encode(&ex.capabilities)),
        ("DeviceInfo{1.2.3,4,5,RMK,..}", encode(&ex.device_info)),
        ("BehaviorConfig{50..120}", encode(&ex.behavior)),
        ("StickyOnKeyReleaseMode::None", encode(&StickyOnKeyReleaseMode::None)),
        (
            "StickyOnKeyReleaseMode::BeforePress",
            encode(&StickyOnKeyReleaseMode::BeforePress),
        ),
        (
            "StickyOnKeyReleaseMode::AfterPress",
            encode(&StickyOnKeyReleaseMode::AfterPress),
        ),
        (
            "StickyOnKeyReleaseMode::AfterRelease",
            encode(&StickyOnKeyReleaseMode::AfterRelease),
        ),
        ("StickyProfile{AfterPress,ignore,500,250}", encode(&ex.sticky_profile)),
        ("AutoMouseLayer{1,2,600,3,except}", encode(&ex.auto_mouse_layer)),
        (
            "ConnectionStatus{Configured,[Conn,Adv],s=1,Ble}",
            encode(&ex.connection)
        ),
        ("ProtocolVersion{1,0}", encode(&ProtocolVersion { major: 1, minor: 0 })),
        ("ProtocolVersion::CURRENT", encode(&ProtocolVersion::CURRENT)),
        ("LockStatus{true,false,2,[(1,2),(3,4)]}", encode(&lock_status),),
        ("BatteryStatus::Unavailable", encode(&BatteryStatus::Unavailable)),
        ("BatteryStatus::Available{Discharging,85}", encode(&ex.battery)),
        ("ChargeState::Charging", encode(&ChargeState::Charging)),
        ("ChargeState::Discharging", encode(&ChargeState::Discharging)),
        ("ChargeState::Unknown", encode(&ChargeState::Unknown)),
        ("BleState::Advertising", encode(&BleState::Advertising)),
        ("BleState::Connected", encode(&BleState::Connected)),
        ("BleState::Inactive", encode(&BleState::Inactive)),
        (
            "BleStatus{Connected,bonded}",
            encode(&BleStatus {
                state: BleState::Connected,
                bonded: true,
                suspended: false,
            })
        ),
        ("UsbState::Disabled", encode(&UsbState::Disabled)),
        ("UsbState::Enabled", encode(&UsbState::Enabled)),
        ("UsbState::Configured", encode(&UsbState::Configured)),
        ("UsbState::Suspended", encode(&UsbState::Suspended)),
        ("SleepState::Active", encode(&SleepState::Active)),
        ("SleepState::Idle", encode(&SleepState::Idle)),
        ("SleepState::Sleep", encode(&SleepState::Sleep)),
        ("SleepState::Dormant", encode(&SleepState::Dormant)),
        ("StorageResetMode::Full", encode(&StorageResetMode::Full)),
        ("StorageResetMode::LayoutOnly", encode(&StorageResetMode::LayoutOnly)),
        ("LayoutChunk{300,[0x0a,0x0b,0x0c]}", encode(&ex.layout)),
        // --- Request payloads: pin field order of the Get/Set structs ---
        (
            "SetKeyRequest{{0,5,13},Morse(7)}",
            encode(&SetKeyRequest {
                position: KeyPosition {
                    layer: 0,
                    row: 5,
                    col: 13
                },
                action: KeyAction::Morse(7),
            }),
        ),
        (
            "GetEncoderRequest{1,2}",
            encode(&GetEncoderRequest {
                encoder_id: 1,
                layer: 2
            })
        ),
        (
            "SetEncoderRequest{1,2,{Morse(3),No}}",
            encode(&SetEncoderRequest {
                encoder_id: 1,
                layer: 2,
                action: ex.encoder
            }),
        ),
        (
            "SetMacroRequest{2,macro}",
            encode(&SetMacroRequest {
                index: 2,
                macro_ops: ex.macro_ops.clone()
            }),
        ),
        (
            "SetComboRequest{3,combo}",
            encode(&SetComboRequest {
                index: 3,
                config: ex.combo.clone()
            })
        ),
        (
            "SetMorseRequest{0,morse}",
            encode(&SetMorseRequest {
                index: 0,
                config: ex.morse.clone()
            })
        ),
        (
            "SetForkRequest{2,fork}",
            encode(&SetForkRequest {
                index: 2,
                config: ex.fork
            })
        ),
        (
            "SetStickyProfileRequest{255,sticky_profile}",
            encode(&SetStickyProfileRequest {
                index: STICKY_PROFILE_DEFAULT,
                config: ex.sticky_profile.clone()
            })
        ),
        (
            "SetAutoMouseLayerRequest{1,auto_mouse_layer}",
            encode(&SetAutoMouseLayerRequest {
                index: 1,
                config: ex.auto_mouse_layer.clone()
            })
        ),
    ];
    let view: alloc::vec::Vec<(&str, &[u8])> = entries.iter().map(|(l, b)| (*l, b.as_slice())).collect();

    let actual = snapshot::format_value_snapshot(
        "snapshots/wire_values.snap",
        "Wire-format TYPE snapshot",
        "# Each entry is the postcard byte encoding of one wire-type exemplar. A diff\n\
         # here means a type's payload encoding changed (field reorder, variant\n\
         # renumber, …). If intentional, bump ProtocolVersion::CURRENT and regenerate:",
        "wire_values",
        &view,
    );
    snapshot::assert_snapshot("snapshots/wire_values.snap", actual);
}

/// Lock down full Rynk frames — the 3-byte header plus postcard payload,
/// COBS-encoded with a trailing `0x00` delimiter — one per feature-independent
/// protocol message: every request, its `Ok` reply, a representative `Err`
/// reply, and every topic push. A diff means the wire format changed; if
/// intentional, regenerate and bump `ProtocolVersion::CURRENT`.
///
/// Requests and replies use SEQ 1 (a reply echoes its request's SEQ); topics
/// always use SEQ 0. The `GetVersion` probe and reply are frozen across all
/// majors. Payloads reuse the shared [`exemplars`], so a frame and its
/// bare-payload entry in `wire_values.snap` stay in lockstep.
///
/// Gated on `host`, the feature superset (`_ble` + `split` + `steno`): the file
/// then holds every gated row exactly once instead of dropping the rows a
/// lesser feature set can't name. Only `bulk` stays out —
/// its payload types differ between host and firmware. Regenerate with
/// `UPDATE_SNAPSHOTS=1 cargo test -p rmk-types --features host`.
#[cfg(feature = "host")]
#[test]
fn wire_frames_locked() {
    let ex = exemplars();

    // Request seq; a reply echoes it. Topics are always seq 0.
    const SEQ: u8 = 1;
    let key_pos = KeyPosition {
        layer: 0,
        row: 5,
        col: 13,
    };
    let set_key = SetKeyRequest {
        position: key_pos,
        action: KeyAction::Morse(7),
    };
    let led = LedIndicator::NUM_LOCK | LedIndicator::SCROLL_LOCK;
    let mut unlock_keys = heapless::Vec::new();
    unlock_keys.push((1, 2)).unwrap();
    unlock_keys.push((3, 4)).unwrap();
    let lock_status = LockStatus {
        locked: true,
        unlocking: false,
        remaining_keys: 2,
        key_positions: unlock_keys,
    };

    let entries: alloc::vec::Vec<(&str, alloc::vec::Vec<u8>)> = alloc::vec![
        // System (0x00xx).
        ("GetVersion request ()", encode_frame(Cmd::GetVersion, SEQ, &())),
        (
            "GetVersion reply Ok(CURRENT)",
            encode_frame(
                Cmd::GetVersion,
                SEQ,
                &Ok::<ProtocolVersion, RynkError>(ProtocolVersion::CURRENT)
            ),
        ),
        (
            "GetCapabilities request ()",
            encode_frame(Cmd::GetCapabilities, SEQ, &())
        ),
        (
            "GetCapabilities reply Ok(DeviceCapabilities{1..21})",
            encode_frame(
                Cmd::GetCapabilities,
                SEQ,
                &Ok::<DeviceCapabilities, RynkError>(ex.capabilities)
            ),
        ),
        ("Reboot request ()", encode_frame(Cmd::Reboot, SEQ, &())),
        (
            "Reboot reply Ok(())",
            encode_frame(Cmd::Reboot, SEQ, &Ok::<(), RynkError>(()))
        ),
        ("BootloaderJump request ()", encode_frame(Cmd::BootloaderJump, SEQ, &())),
        (
            "BootloaderJump reply Ok(())",
            encode_frame(Cmd::BootloaderJump, SEQ, &Ok::<(), RynkError>(())),
        ),
        (
            "StorageReset request StorageResetMode::Full",
            encode_frame(Cmd::StorageReset, SEQ, &StorageResetMode::Full)
        ),
        (
            "StorageReset reply Ok(())",
            encode_frame(Cmd::StorageReset, SEQ, &Ok::<(), RynkError>(()))
        ),
        ("GetLockStatus request ()", encode_frame(Cmd::GetLockStatus, SEQ, &())),
        (
            "GetLockStatus reply Ok(LockStatus{true,false,2,[(1,2),(3,4)]})",
            encode_frame(
                Cmd::GetLockStatus,
                SEQ,
                &Ok::<LockStatus, RynkError>(lock_status.clone())
            ),
        ),
        ("UnlockPoll request ()", encode_frame(Cmd::UnlockPoll, SEQ, &())),
        (
            "UnlockPoll reply Ok(LockStatus{true,false,2,[(1,2),(3,4)]})",
            encode_frame(Cmd::UnlockPoll, SEQ, &Ok::<LockStatus, RynkError>(lock_status.clone())),
        ),
        ("Lock request ()", encode_frame(Cmd::Lock, SEQ, &())),
        (
            "Lock reply Ok(())",
            encode_frame(Cmd::Lock, SEQ, &Ok::<(), RynkError>(()))
        ),
        ("GetLayout request 256", encode_frame(Cmd::GetLayout, SEQ, &256u32)),
        (
            "GetLayout reply Ok(LayoutChunk{300,[0x0a,0x0b,0x0c]})",
            encode_frame(Cmd::GetLayout, SEQ, &Ok::<LayoutChunk, RynkError>(ex.layout.clone())),
        ),
        ("GetDeviceInfo request ()", encode_frame(Cmd::GetDeviceInfo, SEQ, &())),
        (
            "GetDeviceInfo reply Ok(DeviceInfo{1.2.3,4,5,RMK,..})",
            encode_frame(
                Cmd::GetDeviceInfo,
                SEQ,
                &Ok::<DeviceInfo, RynkError>(ex.device_info.clone())
            ),
        ),
        // Keymap / encoder (0x01xx).
        (
            "GetKeyAction request KeyPosition{0,5,13}",
            encode_frame(Cmd::GetKeyAction, SEQ, &key_pos)
        ),
        (
            "GetKeyAction reply Ok(Morse(7))",
            encode_frame(Cmd::GetKeyAction, SEQ, &Ok::<KeyAction, RynkError>(KeyAction::Morse(7))),
        ),
        (
            "SetKeyAction request SetKeyRequest{{0,5,13},Morse(7)}",
            encode_frame(Cmd::SetKeyAction, SEQ, &set_key)
        ),
        (
            "SetKeyAction reply Ok(())",
            encode_frame(Cmd::SetKeyAction, SEQ, &Ok::<(), RynkError>(()))
        ),
        (
            "SetKeyAction reply Err(Invalid)",
            encode_frame(Cmd::SetKeyAction, SEQ, &Err::<(), RynkError>(RynkError::Invalid)),
        ),
        (
            "GetDefaultLayer request ()",
            encode_frame(Cmd::GetDefaultLayer, SEQ, &())
        ),
        (
            "GetDefaultLayer reply Ok(2)",
            encode_frame(Cmd::GetDefaultLayer, SEQ, &Ok::<u8, RynkError>(2)),
        ),
        (
            "SetDefaultLayer request 2",
            encode_frame(Cmd::SetDefaultLayer, SEQ, &2u8)
        ),
        (
            "SetDefaultLayer reply Ok(())",
            encode_frame(Cmd::SetDefaultLayer, SEQ, &Ok::<(), RynkError>(())),
        ),
        (
            "GetEncoderAction request GetEncoderRequest{1,2}",
            encode_frame(
                Cmd::GetEncoderAction,
                SEQ,
                &GetEncoderRequest {
                    encoder_id: 1,
                    layer: 2
                }
            ),
        ),
        (
            "GetEncoderAction reply Ok(EncoderAction{Morse(3),No})",
            encode_frame(Cmd::GetEncoderAction, SEQ, &Ok::<EncoderAction, RynkError>(ex.encoder)),
        ),
        (
            "SetEncoderAction request SetEncoderRequest{1,2,{Morse(3),No}}",
            encode_frame(
                Cmd::SetEncoderAction,
                SEQ,
                &SetEncoderRequest {
                    encoder_id: 1,
                    layer: 2,
                    action: ex.encoder
                },
            ),
        ),
        (
            "SetEncoderAction reply Ok(())",
            encode_frame(Cmd::SetEncoderAction, SEQ, &Ok::<(), RynkError>(())),
        ),
        // Macro (0x02xx).
        ("GetMacro request 2", encode_frame(Cmd::GetMacro, SEQ, &2u8)),
        (
            "GetMacro reply Ok(Macro{[Tap(A),Delay(300),Char(a),Pause]})",
            encode_frame(Cmd::GetMacro, SEQ, &Ok::<Macro, RynkError>(ex.macro_ops.clone())),
        ),
        (
            "SetMacro request SetMacroRequest{2,macro}",
            encode_frame(
                Cmd::SetMacro,
                SEQ,
                &SetMacroRequest {
                    index: 2,
                    macro_ops: ex.macro_ops.clone()
                },
            ),
        ),
        (
            "SetMacro reply Ok(())",
            encode_frame(Cmd::SetMacro, SEQ, &Ok::<(), RynkError>(()))
        ),
        // Combo (0x03xx).
        ("GetCombo request 3", encode_frame(Cmd::GetCombo, SEQ, &3u8)),
        (
            "GetCombo reply Ok(Combo{[Single(A)],Morse(1),L2})",
            encode_frame(Cmd::GetCombo, SEQ, &Ok::<Combo, RynkError>(ex.combo.clone())),
        ),
        (
            "SetCombo request SetComboRequest{3,combo}",
            encode_frame(
                Cmd::SetCombo,
                SEQ,
                &SetComboRequest {
                    index: 3,
                    config: ex.combo.clone()
                }
            ),
        ),
        (
            "SetCombo reply Ok(())",
            encode_frame(Cmd::SetCombo, SEQ, &Ok::<(), RynkError>(()))
        ),
        // Morse (0x04xx).
        ("GetMorse request 0", encode_frame(Cmd::GetMorse, SEQ, &0u8)),
        (
            "GetMorse reply Ok(Morse{TAP->Key(A)})",
            encode_frame(Cmd::GetMorse, SEQ, &Ok::<Morse, RynkError>(ex.morse.clone())),
        ),
        (
            "SetMorse request SetMorseRequest{0,morse}",
            encode_frame(
                Cmd::SetMorse,
                SEQ,
                &SetMorseRequest {
                    index: 0,
                    config: ex.morse.clone()
                }
            ),
        ),
        (
            "SetMorse reply Ok(())",
            encode_frame(Cmd::SetMorse, SEQ, &Ok::<(), RynkError>(()))
        ),
        // Fork (0x05xx).
        ("GetFork request 2", encode_frame(Cmd::GetFork, SEQ, &2u8)),
        (
            "GetFork reply Ok(Fork{Single(A),No,Morse(2)})",
            encode_frame(Cmd::GetFork, SEQ, &Ok::<Fork, RynkError>(ex.fork))
        ),
        (
            "SetFork request SetForkRequest{2,fork}",
            encode_frame(
                Cmd::SetFork,
                SEQ,
                &SetForkRequest {
                    index: 2,
                    config: ex.fork
                }
            ),
        ),
        (
            "SetFork reply Ok(())",
            encode_frame(Cmd::SetFork, SEQ, &Ok::<(), RynkError>(()))
        ),
        // Behavior (0x06xx).
        (
            "GetBehaviorConfig request ()",
            encode_frame(Cmd::GetBehaviorConfig, SEQ, &())
        ),
        (
            "GetBehaviorConfig reply Ok(BehaviorConfig{50..120})",
            encode_frame(
                Cmd::GetBehaviorConfig,
                SEQ,
                &Ok::<BehaviorConfig, RynkError>(ex.behavior)
            ),
        ),
        (
            "SetBehaviorConfig request BehaviorConfig{50..120}",
            encode_frame(Cmd::SetBehaviorConfig, SEQ, &ex.behavior)
        ),
        (
            "SetBehaviorConfig reply Ok(())",
            encode_frame(Cmd::SetBehaviorConfig, SEQ, &Ok::<(), RynkError>(())),
        ),
        (
            "GetStickyProfile request 255",
            encode_frame(Cmd::GetStickyProfile, SEQ, &STICKY_PROFILE_DEFAULT),
        ),
        (
            "GetStickyProfile reply Ok(StickyProfile)",
            encode_frame(
                Cmd::GetStickyProfile,
                SEQ,
                &Ok::<StickyProfile, RynkError>(ex.sticky_profile.clone()),
            ),
        ),
        (
            "SetStickyProfile request SetStickyProfileRequest{255,sticky_profile}",
            encode_frame(
                Cmd::SetStickyProfile,
                SEQ,
                &SetStickyProfileRequest {
                    index: STICKY_PROFILE_DEFAULT,
                    config: ex.sticky_profile.clone(),
                },
            ),
        ),
        (
            "SetStickyProfile reply Ok(())",
            encode_frame(Cmd::SetStickyProfile, SEQ, &Ok::<(), RynkError>(())),
        ),
        (
            "GetKeyGroupPoolUsage request ()",
            encode_frame(Cmd::GetKeyGroupPoolUsage, SEQ, &()),
        ),
        (
            "GetKeyGroupPoolUsage reply Ok(40)",
            encode_frame(Cmd::GetKeyGroupPoolUsage, SEQ, &Ok::<u16, RynkError>(40)),
        ),
        (
            "GetAutoMouseLayer request 1",
            encode_frame(Cmd::GetAutoMouseLayer, SEQ, &1u8),
        ),
        (
            "GetAutoMouseLayer reply Ok(AutoMouseLayer)",
            encode_frame(
                Cmd::GetAutoMouseLayer,
                SEQ,
                &Ok::<AutoMouseLayer, RynkError>(ex.auto_mouse_layer.clone()),
            ),
        ),
        (
            "SetAutoMouseLayer request SetAutoMouseLayerRequest{1,auto_mouse_layer}",
            encode_frame(
                Cmd::SetAutoMouseLayer,
                SEQ,
                &SetAutoMouseLayerRequest {
                    index: 1,
                    config: ex.auto_mouse_layer.clone(),
                },
            ),
        ),
        (
            "SetAutoMouseLayer reply Ok(())",
            encode_frame(Cmd::SetAutoMouseLayer, SEQ, &Ok::<(), RynkError>(())),
        ),
        // Connection (0x07xx).
        (
            "GetConnectionType request ()",
            encode_frame(Cmd::GetConnectionType, SEQ, &())
        ),
        (
            "GetConnectionType reply Ok(Ble)",
            encode_frame(
                Cmd::GetConnectionType,
                SEQ,
                &Ok::<ConnectionType, RynkError>(ConnectionType::Ble)
            ),
        ),
        (
            "GetConnectionStatus request ()",
            encode_frame(Cmd::GetConnectionStatus, SEQ, &())
        ),
        (
            "GetConnectionStatus reply Ok(ConnectionStatus{Configured,[Conn,Adv],s=1,Ble})",
            encode_frame(
                Cmd::GetConnectionStatus,
                SEQ,
                &Ok::<ConnectionStatus, RynkError>(ex.connection.clone())
            ),
        ),
        // Status (0x08xx).
        (
            "GetCurrentLayer request ()",
            encode_frame(Cmd::GetCurrentLayer, SEQ, &())
        ),
        (
            "GetCurrentLayer reply Ok(1)",
            encode_frame(Cmd::GetCurrentLayer, SEQ, &Ok::<u8, RynkError>(1)),
        ),
        ("GetMatrixState request ()", encode_frame(Cmd::GetMatrixState, SEQ, &())),
        (
            "GetMatrixState reply Ok(MatrixState{[0x05,0x00,0x20]})",
            encode_frame(
                Cmd::GetMatrixState,
                SEQ,
                &Ok::<MatrixState, RynkError>(ex.matrix.clone())
            ),
        ),
        ("GetWpm request ()", encode_frame(Cmd::GetWpm, SEQ, &())),
        (
            "GetWpm reply Ok(42)",
            encode_frame(Cmd::GetWpm, SEQ, &Ok::<u16, RynkError>(42))
        ),
        ("GetSleepState request ()", encode_frame(Cmd::GetSleepState, SEQ, &())),
        (
            "GetSleepState reply Ok(Sleep)",
            encode_frame(Cmd::GetSleepState, SEQ, &Ok::<SleepState, RynkError>(SleepState::Sleep)),
        ),
        (
            "GetLedIndicator request ()",
            encode_frame(Cmd::GetLedIndicator, SEQ, &())
        ),
        (
            "GetLedIndicator reply Ok(LedIndicator(Num|Scroll))",
            encode_frame(Cmd::GetLedIndicator, SEQ, &Ok::<LedIndicator, RynkError>(led)),
        ),
        // Connection / status rows behind `_ble` and `split`.
        (
            "SwitchBleProfile request 1",
            encode_frame(Cmd::SwitchBleProfile, SEQ, &1u8)
        ),
        (
            "SwitchBleProfile reply Ok(())",
            encode_frame(Cmd::SwitchBleProfile, SEQ, &Ok::<(), RynkError>(())),
        ),
        (
            "ClearBleProfile request 1",
            encode_frame(Cmd::ClearBleProfile, SEQ, &1u8)
        ),
        (
            "ClearBleProfile reply Ok(())",
            encode_frame(Cmd::ClearBleProfile, SEQ, &Ok::<(), RynkError>(())),
        ),
        (
            "DisconnectBleProfile request 1",
            encode_frame(Cmd::DisconnectBleProfile, SEQ, &1u8),
        ),
        (
            "DisconnectBleProfile reply Ok(())",
            encode_frame(Cmd::DisconnectBleProfile, SEQ, &Ok::<(), RynkError>(())),
        ),
        (
            "GetBatteryStatus request ()",
            encode_frame(Cmd::GetBatteryStatus, SEQ, &())
        ),
        (
            "GetBatteryStatus reply Ok(Available{Discharging,85})",
            encode_frame(Cmd::GetBatteryStatus, SEQ, &Ok::<BatteryStatus, RynkError>(ex.battery)),
        ),
        (
            "GetPeripheralStatus request 1",
            encode_frame(Cmd::GetPeripheralStatus, SEQ, &1u8)
        ),
        (
            "GetPeripheralStatus reply Ok(PeripheralStatus{true,Available{Discharging,85}})",
            encode_frame(
                Cmd::GetPeripheralStatus,
                SEQ,
                &Ok::<PeripheralStatus, RynkError>(PeripheralStatus {
                    connected: true,
                    battery: ex.battery,
                }),
            ),
        ),
        // Topics (0x80xx, server→host push, SEQ 0).
        ("LayerChange topic 3", encode_frame(Cmd::LayerChange, 0, &3u8)),
        ("WpmUpdate topic 42", encode_frame(Cmd::WpmUpdate, 0, &42u16)),
        (
            "ConnectionChange topic ConnectionStatus{Configured,[Conn,Adv],s=1,Ble}",
            encode_frame(Cmd::ConnectionChange, 0, &ex.connection)
        ),
        (
            "SleepState topic Sleep",
            encode_frame(Cmd::SleepState, 0, &SleepState::Sleep)
        ),
        (
            "LedIndicatorChange topic LedIndicator(Num|Scroll)",
            encode_frame(Cmd::LedIndicatorChange, 0, &led)
        ),
        (
            "BatteryStatusChange topic Available{Discharging,85}",
            encode_frame(Cmd::BatteryStatusChange, 0, &ex.battery)
        ),
    ];
    let view: alloc::vec::Vec<(&str, &[u8])> = entries.iter().map(|(l, b)| (*l, b.as_slice())).collect();

    let actual = snapshot::format_value_snapshot(
        "snapshots/wire_frames.snap",
        "Wire-format FRAME snapshot",
        "# Each entry is a full Rynk frame — a 3-byte header (CMD u16 LE + SEQ u8) + postcard\n\
         # payload, COBS-encoded with a trailing 0x00 delimiter — one per protocol message; the\n\
         # label names the decoded payload (`()` = empty). A diff means the header, a CMD number,\n\
         # or a message frame changed. If intentional, bump ProtocolVersion::CURRENT and regenerate:",
        "wire_frames",
        &view,
    );
    snapshot::assert_snapshot("snapshots/wire_frames.snap", actual);
}

/// The human-readable protocol reference under `docs/`, rendered from the
/// `ENDPOINT_META`/`TOPIC_META` tables. Those tables are not feature-gated, so
/// every feature set renders identical output; a diff fails CI (regenerate with
/// `UPDATE_SNAPSHOTS=1`), keeping the doc in lockstep with the wire contract.
mod protocol_reference {
    extern crate alloc;
    extern crate std;

    use alloc::format;
    use alloc::string::String;
    use alloc::vec::Vec;
    use std::path::PathBuf;

    use super::super::command::{ENDPOINT_META, EndpointMeta, TOPIC_META, TopicMeta};
    use super::super::{
        RYNK_BLE_CHUNK_SIZE, RYNK_HEADER_SIZE, RYNK_HID_REPORT_SIZE, RYNK_INPUT_CHAR_UUID, RYNK_MAGIC,
        RYNK_OUTPUT_CHAR_UUID, RYNK_SERVICE_UUID, RYNK_USB_INTERFACE_CLASS, RYNK_USB_INTERFACE_PROTOCOL,
        RYNK_USB_INTERFACE_SUBCLASS, RynkError,
    };
    use super::ProtocolVersion;
    use super::snapshot::assert_snapshot_at;

    /// Repo-relative location of the generated page.
    const DOC_PATH: &str = "docs/docs/main/docs/development/rynk_protocol.md";

    /// One-line meaning per `RynkError` variant, in declaration order. Hand-listed
    /// like `round_trip_rynk_error_and_result`: add a row when the enum grows.
    const ERRORS: &[(RynkError, &str)] = &[
        (RynkError::Malformed, "The request could not be decoded."),
        (
            RynkError::NotReady,
            "The device is not in a state to satisfy the request.",
        ),
        (
            RynkError::StorageFault,
            "Persistent storage failed (flash read, write or erase error).",
        ),
        (RynkError::Internal, "Internal firmware fault."),
        (
            RynkError::Unimplemented,
            "The command is recognized but its handler is not implemented yet.",
        ),
        (
            RynkError::Invalid,
            "The request decoded cleanly but is semantically invalid (out-of-range index, bad value).",
        ),
        (
            RynkError::UnknownCmd,
            "The frame is well-formed but its CMD is unknown to this firmware.",
        ),
        (
            RynkError::Locked,
            "The command is gated by the lock and this connection is locked (see Lock).",
        ),
        (
            RynkError::Busy,
            "Transient backpressure: the reply did not fit beside pipelined requests still queued. Retry once they complete.",
        ),
    ];

    /// `u128` UUID constant as the canonical 8-4-4-4-12 string.
    fn uuid(value: u128) -> String {
        let hex = format!("{value:032x}");
        format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
    }

    /// Pull the doc text (Notes) and `cfg` feature out of a row's stringified
    /// attributes. `///` docs stringify as raw strings `#[doc = r"…"]`, wrapping
    /// after `doc =` when long — hence the whitespace skip and raw-delimiter scan.
    fn parse_attrs(attrs: &str) -> (String, Option<&str>) {
        let mut notes = String::new();
        let mut rest = attrs;
        while let Some(i) = rest.find("doc =") {
            rest = rest[i + 5..].trim_start();
            rest = rest.strip_prefix('r').unwrap_or(rest);
            let hashes = rest.len() - rest.trim_start_matches('#').len();
            rest = &rest[hashes..]; // now at the opening quote
            let close = format!("\"{}", "#".repeat(hashes));
            let Some(body) = rest.strip_prefix('"').and_then(|s| s.split(&close).next()) else {
                break;
            };
            if !notes.is_empty() {
                notes.push(' ');
            }
            notes.push_str(body.trim());
            rest = &rest[1 + body.len() + close.len()..];
        }
        // Rustdoc intra-links render as broken md links; keep just the code span.
        let notes = notes.replace("[`", "`").replace("`]", "`");
        let feature = attrs.find("feature = \"").and_then(|i| {
            let s = &attrs[i + 11..];
            s.find('"').map(|end| &s[..end])
        });
        (notes, feature)
    }

    /// Render `rows` as a column-aligned GFM table.
    fn table(header: &[&str], rows: &[Vec<String>]) -> String {
        let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
        for row in rows {
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.chars().count());
            }
        }
        let mut out = String::new();
        let emit = |out: &mut String, cells: &[String]| {
            out.push('|');
            for (w, cell) in widths.iter().zip(cells) {
                out.push_str(&format!(" {:w$} |", cell, w = w));
            }
            out.push('\n');
        };
        emit(&mut out, &header.iter().map(|h| String::from(*h)).collect::<Vec<_>>());
        emit(&mut out, &widths.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>());
        for row in rows {
            emit(&mut out, row);
        }
        out
    }

    fn endpoint_rows() -> Vec<Vec<String>> {
        ENDPOINT_META
            .iter()
            .map(
                |EndpointMeta {
                     name,
                     cmd,
                     request,
                     response,
                     attrs,
                 }| {
                    let (notes, feature) = parse_attrs(attrs);
                    let feature = feature.map(|f| format!("`{f}`")).unwrap_or_default();
                    alloc::vec![
                        format!("`0x{cmd:04X}`"),
                        format!("`{name}`"),
                        format!("`{request}`"),
                        format!("`{response}`"),
                        feature,
                        notes,
                    ]
                },
            )
            .collect()
    }

    fn topic_rows() -> Vec<Vec<String>> {
        TOPIC_META
            .iter()
            .map(
                |TopicMeta {
                     name,
                     cmd,
                     payload,
                     attrs,
                 }| {
                    let (notes, feature) = parse_attrs(attrs);
                    alloc::vec![
                        format!("`0x{cmd:04X}`"),
                        format!("`{name}`"),
                        format!("`{payload}`"),
                        feature.map(|f| format!("`{f}`")).unwrap_or_default(),
                        notes,
                    ]
                },
            )
            .collect()
    }

    fn render() -> String {
        let v = ProtocolVersion::CURRENT;
        format!(
            "{header}\n\n\
             # Rynk Protocol Reference\n\n\
             Current protocol version: **{major}.{minor}**.\n\n\
             Every transport (USB vendor bulk, BLE GATT, BLE HID) carries the same frame — a {header_size}-byte header plus a [postcard](https://docs.rs/postcard)-encoded payload:\n\n\
             ```text\n\
             ┌──────────────┬───────────┐\n\
             │  CMD u16 LE  │  SEQ u8   │  ← 3-byte header\n\
             ├──────────────┴───────────┤\n\
             │ postcard-encoded payload │\n\
             └──────────────────────────┘\n\
             ```\n\n\
             On the wire the whole frame is COBS-encoded and terminated by a single `0x00` delimiter, so the byte stream is self-synchronizing.\n\n\
             - **Requests** use CMD `0x0000..=0x7FFF`. The response echoes CMD and SEQ and wraps its payload in postcard `Result<T, RynkError>` (`T = ()` for `Set*`).\n\
             - **Topics** use CMD `0x8000..=0xFFFF` (server → host push, SEQ `0`, bare payload).\n\n\
             Which commands a firmware answers depends on the RMK Cargo features it was built with: a row with no **Feature** is present once `rynk` is on, and the rest need their feature (`_ble`, `split`, …) compiled in. A command the firmware wasn't built with answers `UnknownCmd`.\n\n\
             ## Transports\n\n\
             The same COBS-framed byte stream runs over every transport; only how a host finds and opens the link differs.\n\n\
             {transports}\n\
             A [dongle](../features/dongle) relays these frames untouched, so a host talks to the dongle's USB interface exactly as it would to the keyboard.\n\n\
             ## Sizing and bulk transfer\n\n\
             Each peer holds one frame in a buffer of `rynk_buffer_size` bytes (a `[rmk]` option, see [RMK config](../configuration/rmk_config#rynk-protocol-configuration)). The largest payload a frame can carry is what remains after COBS overhead, the delimiter, and the {header_size}-byte header; the firmware reports it as `DeviceCapabilities.max_payload_size`. Read the capabilities and size requests from them rather than assuming a fixed limit.\n\n\
             `DeviceCapabilities::max_connections` reports the maximum simultaneous BLE host and dongle connections: 0 without BLE, otherwise `[ble] max_connections` (1 by default). USB and split peripheral links are excluded.\n\n\
             `DeviceCapabilities` also advertises `bulk_transfer_supported` and the paging strides `max_bulk_keys` (worst-case keys per `GetKeymapBulk` page) and `max_bulk_items` (worst-case entries per `GetComboBulk`/`GetMorseBulk` page). A bulk read names a start — for the keymap `(layer, row, col)`, read forward through the flat row-major, layer-major keymap; for combos and morses a slot index — and returns as many consecutive entries as fit in one payload, or fewer at the end. A host pages by advancing its start by the stride; a short page ends the read. A bulk write carries a start plus a list of entries and is packed by encoded size up to `max_payload_size`. A reply that does not fit beside other pipelined requests answers `Busy`; retry once they complete.\n\n\
             `GetLayout` serves the compressed layout blob {ble_chunk} bytes per call: the request is a byte offset and `LayoutChunk` carries `total_len` plus that page's bytes. `GetMacro`/`SetMacro` move one whole macro per call, a `MacroOp` list indexed below `max_macros`; every macro shares one buffer of `macro_space_size` bytes, in the list's postcard encoding plus a length prefix per slot, so a write that no longer fits answers `Invalid`; `macros_writable` is false on a firmware without storage, whose `SetMacro` answers `Unimplemented`.\n\n\
             `GetStickyProfile`/`SetStickyProfile` read and write one `StickyProfile` by index: `0..max_sticky_profiles` for named profiles (numbered alphabetically as configured), or `255` for the default profile. Each profile's `ignore` group holds up to `max_key_group_items` custom actions or positions (built-in groups don't count toward this limit). `SetStickyProfile` answers `Invalid` if the index is out of range or the shared key-group pool is full, and `Malformed` if `ignore` exceeds `max_key_group_items`.\n\n\
             Sticky profiles and auto-mouse layers keep their key groups' custom items in one pool of `key_group_pool_size` entries: each custom item takes one entry, and built-in groups take none. `GetKeyGroupPoolUsage` reports how many entries are currently in use, and `key_group_fits` (`Client::key_group_fits` / `RynkClient.key_group_fits` in `rynk-wasm`) checks both `max_key_group_items` and `key_group_pool_size` before writing.\n\n\
             `GetAutoMouseLayer`/`SetAutoMouseLayer` read and write one `AutoMouseLayer` by index, below `num_auto_mouse_layers`: the entries the firmware was configured with, which a host can edit but not add to. Its `deactivate_except` group follows the same limits as `ignore`. `SetAutoMouseLayer` also answers `Invalid` if `target_layer` is not below `num_layers`, or `timeout_ms` or `threshold` is 0.\n\n\
             ## Connections\n\n\
             `DeviceCapabilities` lists the BLE profiles a host can address: host profiles `0..num_ble_profiles`, plus the dongle profile at index `dongle_profile` when it is set. The profile commands below answer `Invalid` for any other index.\n\n\
             `GetConnectionStatus` returns every profile at once, and each `ConnectionChange` push carries the same payload. `ble[i]` is profile `i`, so `ble` holds the host profiles, then the dongle profile; without BLE (`ble_enabled` false) its entries stay `Inactive`. `selected` is the profile that carries input when BLE is active. `state` is `Connected` only when the profile has an encrypted link that can carry input. `bonded` reports whether the profile has a paired host, and is false while the selected profile waits to pair a new one. `suspended` reports whether the connected host sent HID suspend.\n\n\
             The transport that carries input follows one rule: USB is ready when `usb` is `Configured` or `Suspended`, BLE is ready when `ble[selected].state` is `Connected`, and `preferred` decides when both are ready; `ConnectionStatus::decide_active()` (`decide_active_connection` in `rynk-wasm`) applies this rule. `GetConnectionType` returns only `preferred`.\n\n\
             {profile_actions}\n\
             These commands answer `Ok` once the keyboard accepts the action, before it takes effect; watch `ConnectionChange` for the result. `NotReady` means earlier profile actions are still pending; retry. If the action closes the link the request arrived on, the link can drop before the reply arrives, but the action still runs.\n\n\
             Disconnecting or clearing the selected profile starts a new advertising period for a new host, the same as holding its profile key; `bonded` is false meanwhile. A disconnected profile keeps its bond as a fallback: the old host can't reconnect while the profile waits, and the bond comes back if no new host pairs before advertising ends or a profile is selected, the same one included. A profile that isn't selected stays offline until it is, and other profiles keep their connections.\n\n\
             ## Errors\n\n\
             A request's response is postcard `Result<T, RynkError>`; the `Err` side is one of these variants.\n\n\
             {errors}\n\
             ## Lock\n\n\
             Commands that can flash firmware, wipe storage, or read the matrix sit behind a physical-presence unlock. `BootloaderJump`, `StorageReset`, `GetMatrixState`, and (with `_ble`) `ClearBleProfile` and `DisconnectBleProfile` always need an unlocked connection; every `Set*` command joins them when the firmware was built with `[host] write_requires_unlock = true`. A gated command on a locked connection answers `Locked` and does nothing. `GetLockStatus`, `UnlockPoll`, and `Lock` are never gated.\n\n\
             The lock belongs to the connection and starts locked; `Lock` or disconnection relocks it. To unlock, a host polls `UnlockPoll` while the user holds the challenge keys that `LockStatus.key_positions` reports (`[host].unlock_keys`); the connection is unlocked once `locked` clears. With no `unlock_keys` configured the challenge is empty and the gated commands can never be unlocked; a firmware built with `[host] insecure = true` starts unlocked and ignores `Lock`. See [Rynk](../features/rynk#locking-dangerous-operations) for the user-facing side.\n\n\
             ## Endpoints\n\n\
             {endpoints}\n\
             ## Topics\n\n\
             Topics are best-effort pushes; the `Get*` endpoints above mirror their payloads so a host can recover a missed push.\n\n\
             {topics}",
            header = "<!-- GENERATED — do not edit. Rendered from the `endpoints!`/`topics!` tables in\n     rmk-types/src/protocol/rynk/command.rs by the template in rmk-types/src/protocol/rynk/tests.rs.\n     Regenerate from the rmk-types/ directory with:\n     UPDATE_SNAPSHOTS=1 cargo test -p rmk-types --features rynk protocol_reference -->",
            major = v.major,
            minor = v.minor,
            header_size = RYNK_HEADER_SIZE,
            ble_chunk = RYNK_BLE_CHUNK_SIZE,
            transports = table(
                &["Transport", "How the host reaches it"],
                &[
                    alloc::vec![
                        String::from("USB vendor bulk"),
                        format!(
                            "A vendor-specific interface with class/subclass/protocol `0x{:02X}`/`0x{:02X}`/`0x{:02X}` and one bulk IN + one bulk OUT endpoint. Hosts discover keyboards by that interface triple, not by VID/PID. An MS OS 2.0 descriptor binds it to WinUSB, so Windows needs no driver. The firmware also prefixes its USB serial number with `{}` as an informational marker.",
                            RYNK_USB_INTERFACE_CLASS,
                            RYNK_USB_INTERFACE_SUBCLASS,
                            RYNK_USB_INTERFACE_PROTOCOL,
                            RYNK_MAGIC
                        ),
                    ],
                    alloc::vec![
                        String::from("BLE GATT"),
                        format!(
                            "Service `{}` with two characteristics: the host writes request bytes to `output_data` (`{}`) and subscribes to notifications on `input_data` (`{}`). Both require an encrypted link. A single write or notification carries at most {} bytes; a longer frame spans several.",
                            uuid(RYNK_SERVICE_UUID),
                            uuid(RYNK_OUTPUT_CHAR_UUID),
                            uuid(RYNK_INPUT_CHAR_UUID),
                            RYNK_BLE_CHUNK_SIZE
                        ),
                    ],
                    alloc::vec![
                        String::from("BLE HID"),
                        format!(
                            "A vendor HID report (usage page `0xFF14`, usage `0x61`) alongside the keyboard's HID-over-GATT service, so a bonded keyboard is reachable through the OS HID stack (for example WebHID) without a second pairing. Each report is exactly {} bytes: the host splits a frame across reports and zero-pads the last one, and the receiver treats padding as empty COBS frames.",
                            RYNK_HID_REPORT_SIZE
                        ),
                    ],
                ]
            ),
            profile_actions = table(
                &["Command", "Effect", "Bond", "Needs unlock"],
                &[
                    [
                        "`SwitchBleProfile`",
                        "Selects the profile and advertises if it has no connection.",
                        "Kept",
                        "No"
                    ],
                    [
                        "`DisconnectBleProfile`",
                        "Closes the profile's connection; the selected profile then waits for a new host.",
                        "Kept until a new host pairs",
                        "Yes"
                    ],
                    [
                        "`ClearBleProfile`",
                        "Closes the profile's connection; the selected profile then waits for a new host.",
                        "Deleted, even if offline",
                        "Yes"
                    ],
                ]
                .map(|row| row.map(String::from).to_vec())
            ),
            errors = table(
                &["Variant", "Meaning"],
                &ERRORS
                    .iter()
                    .map(|(e, meaning)| alloc::vec![format!("`{e:?}`"), String::from(*meaning)])
                    .collect::<Vec<_>>()
            ),
            endpoints = table(
                &["CMD", "Name", "Request", "Response", "Feature", "Notes"],
                &endpoint_rows()
            ),
            topics = table(&["CMD", "Name", "Payload", "Feature", "Notes"], &topic_rows()),
        )
    }

    #[test]
    fn protocol_reference_is_current() {
        // rmk-types/../ is the repo root.
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(DOC_PATH);
        assert_snapshot_at(path, render());
    }
}
