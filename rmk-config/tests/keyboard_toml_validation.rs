//! Keyboard TOML validation through the same public config views
//! `#[rmk_keyboard]` consumes. Every bundled `use_config` example must parse
//! and resolve, which guards the whole authoring surface:
//! unknown keys anywhere trip `deny_unknown_fields`, a stale legacy
//! `keymap = [[[…]]]` is rejected, and a mis-sized `map` fails keymap
//! resolution.

use std::path::Path;

use rmk_config::KeyboardTomlConfig;

const MINIMAL_KEYBOARD_TOML: &str = r#"
[keyboard]
name = "RMK Test"
vendor_id = 0x4c4b
product_id = 0x4643
chip = "rp2040"

[matrix]
row_pins = ["PIN_0", "PIN_1"]
col_pins = ["PIN_2", "PIN_3"]

[layout]
rows = 2
cols = 2
"#;

fn write_temp_keyboard_toml(name: &str, content: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "rmk-{name}-{}-{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, content).unwrap();
    path
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("<panic>")
        .to_string()
}

#[test]
fn all_use_config_examples_resolve() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/use_config");

    let mut dirs: Vec<_> = std::fs::read_dir(&root)
        .expect("read examples/use_config")
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.join("keyboard.toml").exists())
        .collect();
    dirs.sort();

    // `new_from_toml_path` panics on bad config, so collect per-example results
    // to report every failure at once instead of aborting on the first.
    std::panic::set_hook(Box::new(|_| {}));
    let mut failures = Vec::new();
    for dir in dirs {
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        let toml = dir.join("keyboard.toml");
        let outcome = std::panic::catch_unwind(|| {
            let config = KeyboardTomlConfig::new_from_toml_path(&toml);
            config.identity().unwrap_or_else(|e| panic!("identity(): {e}"));
            config.hardware().unwrap_or_else(|e| panic!("hardware(): {e}"));
            config.behavior().unwrap_or_else(|e| panic!("behavior(): {e}"));
            config.keymap().unwrap_or_else(|e| panic!("keymap(): {e}"));
            config.layout().unwrap_or_else(|e| panic!("layout(): {e}"));
            config.host();
        });
        if let Err(payload) = outcome {
            let msg = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("<panic>");
            failures.push(format!("{name}: {msg}"));
        }
    }
    let _ = std::panic::take_hook();

    assert!(
        failures.is_empty(),
        "examples failed to resolve:\n{}",
        failures.join("\n")
    );
}

#[test]
fn optional_sections_preserve_storage_presence_and_boolean_overrides() {
    let keyboard = MINIMAL_KEYBOARD_TOML.replace("[keyboard]", "[keyboard]\nusb_enable = true");
    for (sections, defmt_log, storage) in [
        ("", true, None),
        ("[dependency]\n[storage]", true, Some((false, false))),
        ("[storage]\nenabled = false", true, None),
        (
            "[dependency]\ndefmt_log = false\n[storage]\nclear_storage = true\nclear_layout = true",
            false,
            Some((true, true)),
        ),
    ] {
        let config: KeyboardTomlConfig = toml::from_str(&format!("{keyboard}\n{sections}")).unwrap();
        let hardware = config.hardware().unwrap();
        assert_eq!(hardware.dependency.defmt_log, defmt_log, "{sections}");
        assert_eq!(
            hardware.storage.map(|s| (s.clear_storage, s.clear_layout)),
            storage,
            "{sections}"
        );
    }
}

#[test]
fn dcdc_defaults_follow_the_board_preset_and_user_overrides() {
    for (model, settings, expected) in [
        ("board = 'nice!nano_v2'", "", (true, true)),
        ("chip = 'nrf52840'", "", (false, false)),
        ("chip = 'nrf52840'", "[chip.nrf52840]\ndcdc_reg1 = true", (false, true)),
    ] {
        let keyboard = MINIMAL_KEYBOARD_TOML.replace("chip = \"rp2040\"", model);
        let path = write_temp_keyboard_toml("dcdc-defaults", &format!("{keyboard}\n{settings}"));
        let config = KeyboardTomlConfig::new_from_toml_path(&path);
        std::fs::remove_file(path).unwrap();
        let chip = config.hardware().unwrap().chip_config;
        assert_eq!((chip.dcdc_reg0, chip.dcdc_reg1), expected, "{model} {settings}");
    }
}

#[test]
fn direct_pin_polarity_defaults_to_active_low_in_rust_and_toml() {
    let matrix: rmk_config::MatrixConfig =
        toml::from_str("matrix_type = 'direct_pin'\ndirect_pins = [['PIN_0']]").unwrap();
    assert!(matrix.direct_pin_low_active);
    assert!(rmk_config::MatrixConfig::default().direct_pin_low_active);
}

#[test]
fn optional_flags_preserve_required_ble_and_pin_fields() {
    assert!(toml::from_str::<rmk_config::BleConfig>("use_2m_phy = false").is_err());
    assert!(toml::from_str::<rmk_config::EncoderConfig>("pin_a = 'PIN_0'").is_err());
    assert!(toml::from_str::<rmk_config::SerialConfig>("instance = 'PIO0'\ntx_pin = 'PIN_0'").is_err());
}

#[test]
fn host_unlock_keys_reject_too_many_entries() {
    let path = write_temp_keyboard_toml(
        "host-unlock-too-many",
        &format!(
            "{MINIMAL_KEYBOARD_TOML}\n{}",
            r#"
[host]
unlock_keys = [[0, 0], [0, 1], [1, 0], [1, 1], [0, 0]]
"#
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);

    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(|| config.host());
    let _ = std::panic::take_hook();
    std::fs::remove_file(path).ok();

    let Err(payload) = result else {
        panic!("host unlock_keys over max must panic");
    };
    let msg = panic_message(payload);
    assert!(
        msg.contains("[host].unlock_keys has 5 entries") && msg.contains("max is 4"),
        "unexpected error: {msg}"
    );
}

#[test]
fn dfu_unlock_keys_reject_too_many_entries() {
    let path = write_temp_keyboard_toml(
        "dfu-unlock-too-many",
        &format!(
            "{MINIMAL_KEYBOARD_TOML}\n{}",
            r#"
[dfu]
unlock_keys = [[0, 0], [0, 1], [1, 0], [1, 1], [0, 0]]
"#
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);
    let result = config.hardware();
    std::fs::remove_file(path).ok();

    let Err(msg) = result else {
        panic!("dfu unlock_keys over max must fail hardware resolution");
    };
    assert!(
        msg.contains("[dfu].unlock_keys has 5 entries") && msg.contains("max is 4"),
        "unexpected error: {msg}"
    );
}

#[test]
fn dfu_unlock_keys_reject_positions_outside_layout() {
    let path = write_temp_keyboard_toml(
        "dfu-unlock-outside-layout",
        &format!(
            "{MINIMAL_KEYBOARD_TOML}\n{}",
            r#"
[dfu]
unlock_keys = [[0, 0], [2, 0]]
"#
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);
    let result = config.hardware();
    std::fs::remove_file(path).ok();

    let Err(msg) = result else {
        panic!("dfu unlock_keys outside layout must fail hardware resolution");
    };
    assert!(
        msg.contains("[dfu].unlock_keys position (2, 0)") && msg.contains("outside the 2x2 matrix"),
        "unexpected error: {msg}"
    );
}

#[test]
fn battery_adc_rejects_zero_divider_total() {
    let path = write_temp_keyboard_toml(
        "battery-zero-divider-total",
        &format!(
            r#"{}
[battery]
battery_adc_pin = "P0_02"
adc_divider_total = 0
"#,
            MINIMAL_KEYBOARD_TOML.replace("rp2040", "nrf52840")
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);
    let result = config.hardware();
    std::fs::remove_file(path).ok();

    let Err(msg) = result else {
        panic!("zero battery ADC divider total must fail hardware resolution");
    };
    assert!(
        msg.contains("adc_divider_total") && msg.contains("greater than zero"),
        "unexpected error: {msg}"
    );
}

#[test]
fn split_keyboard_on_board_with_default_battery_resolves() {
    let path = write_temp_keyboard_toml(
        "split-board-battery",
        r#"
[keyboard]
name = "RMK Test"
vendor_id = 0x4c4b
product_id = 0x4643
board = "nice!nano_v2"

[layout]
rows = 1
cols = 2

[split]
connection = "ble"
central_side = "right"

[split.central]
rows = 1
cols = 1
row_offset = 0
col_offset = 0
[split.central.battery]
battery_adc_pin = "P0_05"
[split.central.matrix]
matrix_type = "normal"
row_pins = ["P0_02"]
col_pins = ["P0_03"]

[[split.peripheral]]
rows = 1
cols = 1
row_offset = 0
col_offset = 1
[split.peripheral.matrix]
matrix_type = "normal"
row_pins = ["P0_02"]
col_pins = ["P0_03"]
"#,
    );
    let configs = [
        KeyboardTomlConfig::new_from_toml_path(&path),
        KeyboardTomlConfig::new_from_toml_path_with_event_defaults(&path),
    ];
    std::fs::remove_file(path).unwrap();

    for config in configs {
        let central = config.resolve_battery_config(None).unwrap();
        assert_eq!(central.battery_adc_pin.as_deref(), Some("P0_05"));
        let peripheral = config.resolve_battery_config(Some(0)).unwrap();
        assert_eq!(peripheral.battery_adc_pin.as_deref(), Some("vddh"));
        let constants = config.build_constants(&["split", "_ble"]).unwrap();
        assert_eq!(constants.split_battery_peripheral_ids, [0]);
        assert_eq!(
            constants.paired_battery_central_side,
            Some(rmk_config::SplitSide::Right)
        );
    }
}

/// Unknown keys in the sections users edit most must be rejected, not
/// silently dropped (pre-fix they surfaced as a misleading "X is required"
/// error that never named the typo).
#[test]
fn unknown_keys_are_rejected() {
    let cases = [
        ("top-level section typo", "[matirx]\nrow_pins = []\n", "matirx"),
        ("[matrix] field typo", "[matrix]\nrow_pin = [\"P0_01\"]\n", "row_pin"),
        (
            "[keyboard] field typo",
            "[keyboard]\nname = \"x\"\nvendor_di = 1\n",
            "vendor_di",
        ),
    ];

    std::panic::set_hook(Box::new(|_| {}));
    for (case, toml, typo) in cases {
        let path = std::env::temp_dir().join(format!("rmk-deny-{}-{typo}.toml", std::process::id()));
        std::fs::write(&path, toml).unwrap();
        let result = std::panic::catch_unwind(|| KeyboardTomlConfig::new_from_toml_path_with_event_defaults(&path));
        std::fs::remove_file(&path).ok();

        let payload = result.err().unwrap_or_else(|| panic!("{case}: accepted silently"));
        let msg = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("<panic>");
        assert!(
            msg.contains("unknown field") && msg.contains(typo),
            "{case}: error should name `{typo}`, got: {msg}"
        );
    }
    let _ = std::panic::take_hook();
}

#[test]
fn alias_keys_reject_delimiter_characters() {
    let path = write_temp_keyboard_toml(
        "alias-bad-key",
        &format!(
            "{MINIMAL_KEYBOARD_TOML}\n{}",
            r#"
[aliases]
"bad(name" = "A"

[keymap]

[[keymap.layer]]
keys = "A A A A"
"#
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);
    let result = config.keymap();
    std::fs::remove_file(path).ok();

    let Err(msg) = result else {
        panic!("alias key with a delimiter must fail keymap resolution");
    };
    assert!(
        msg.contains("bad(name") && msg.contains("must not contain"),
        "unexpected error: {msg}"
    );
}

#[test]
fn dfu_storage_conflict_reports_explicit_storage_keys() {
    let cases = [
        (
            "dfu-start-addr",
            "[dfu]\n\n[storage]\nstart_addr = 0x100000\n",
            true,
            false,
        ),
        ("dfu-num-sectors", "[dfu]\n\n[storage]\nnum_sectors = 8\n", false, true),
        (
            "dfu-both",
            "[dfu]\n\n[storage]\nstart_addr = 0x100000\nnum_sectors = 8\n",
            true,
            true,
        ),
    ];
    for (name, extra, expect_start, expect_sectors) in cases {
        let path = write_temp_keyboard_toml(name, &format!("{MINIMAL_KEYBOARD_TOML}\n{}", extra));
        let config = KeyboardTomlConfig::new_from_toml_path(&path);
        std::fs::remove_file(path).ok();

        let conflict = config
            .dfu_storage_conflict()
            .unwrap_or_else(|| panic!("{name}: expected a conflict"));
        assert_eq!(
            (conflict.start_addr_set, conflict.num_sectors_set),
            (expect_start, expect_sectors),
            "{name}: unexpected conflict flags"
        );
    }
}

#[test]
fn dfu_storage_num_sectors_ignores_chip_default() {
    let keyboard = MINIMAL_KEYBOARD_TOML.replace("chip = \"rp2040\"", "chip = \"nrf52840\"");
    for (storage, expected) in [
        ("", 8),
        ("[storage]\nstart_addr = 0x100000\n", 8),
        ("[storage]\nnum_sectors = 6\n", 6),
    ] {
        let path = write_temp_keyboard_toml("dfu-num-sectors", &format!("{keyboard}\n[dfu]\n{storage}"));
        let config = KeyboardTomlConfig::new_from_toml_path(&path);
        std::fs::remove_file(path).ok();
        assert_eq!(
            config.hardware().unwrap().storage.unwrap().num_sectors,
            expected,
            "{storage}"
        );
    }
}

#[test]
fn dfu_storage_conflict_absent_without_user_storage() {
    let cases = [
        ("dfu-only", "[dfu]\n"),
        ("dfu-empty-storage", "[dfu]\n\n[storage]\n"),
        ("storage-only", "[storage]\nstart_addr = 0x100000\nnum_sectors = 8\n"),
    ];
    for (name, extra) in cases {
        let path = write_temp_keyboard_toml(name, &format!("{MINIMAL_KEYBOARD_TOML}\n{}", extra));
        let config = KeyboardTomlConfig::new_from_toml_path(&path);
        std::fs::remove_file(path).ok();

        assert!(config.dfu_storage_conflict().is_none(), "{name}: expected no conflict");
    }
}

#[test]
fn split_side_dfu_replaces_global_per_side() {
    let path = write_temp_keyboard_toml(
        "split-side-dfu",
        &format!(
            "{MINIMAL_KEYBOARD_TOML}\n{}",
            r#"
[split]
connection = "serial"

[split.central]
rows = 1
cols = 2
row_offset = 0
col_offset = 0
[split.central.matrix]
matrix_type = "normal"
row_pins = ["PIN_0"]
col_pins = ["PIN_1"]

[[split.peripheral]]
rows = 1
cols = 1
row_offset = 1
col_offset = 2
[split.peripheral.matrix]
matrix_type = "normal"
row_pins = ["PIN_2"]
col_pins = ["PIN_3"]

[dfu]
led = "PIN_4"
[dfu.external_flash]
driver = "w25q"
flash_size = 8388608
spi = { instance = "SPI0", sck = "PIN_5", mosi = "PIN_6", miso = "PIN_7", cs = "PIN_8" }

[split.peripheral.dfu]
led = "PIN_9"
"#
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);
    std::fs::remove_file(path).ok();

    // Central: global [dfu] with external flash.
    let central = config.split_side_dfu(None).unwrap().unwrap();
    assert_eq!(central.led.map(|l| l.pin), Some("PIN_4".into()));
    assert!(
        central.external_flash.is_some(),
        "central should keep the external flash"
    );

    // Peripheral: own section completely replaces the global one.
    let peripheral = config.split_side_dfu(Some(0)).unwrap().unwrap();
    assert_eq!(peripheral.led.map(|l| l.pin), Some("PIN_9".into()));
    assert!(
        peripheral.external_flash.is_none(),
        "peripheral's own [split.peripheral.dfu] must drop the external flash"
    );
}

#[test]
fn split_side_dfu_falls_back_to_global() {
    let path = write_temp_keyboard_toml(
        "split-side-dfu-fallback",
        &format!(
            "{MINIMAL_KEYBOARD_TOML}\n{}",
            r#"
[split]
connection = "serial"

[split.central]
rows = 1
cols = 2
row_offset = 0
col_offset = 0
[split.central.matrix]
matrix_type = "normal"
row_pins = ["PIN_0"]
col_pins = ["PIN_1"]

[[split.peripheral]]
rows = 1
cols = 1
row_offset = 1
col_offset = 2
[split.peripheral.matrix]
matrix_type = "normal"
row_pins = ["PIN_2"]
col_pins = ["PIN_3"]

[dfu]
led = "PIN_4"
"#
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);
    std::fs::remove_file(path).ok();

    // No per-side section: both sides use the global [dfu].
    let central = config.split_side_dfu(None).unwrap().unwrap();
    let peripheral = config.split_side_dfu(Some(0)).unwrap().unwrap();
    assert_eq!(central.led.map(|l| l.pin), Some("PIN_4".into()));
    assert_eq!(peripheral.led.map(|l| l.pin), Some("PIN_4".into()));
}

#[test]
fn split_central_dfu_replaces_global_for_central_only() {
    let path = write_temp_keyboard_toml(
        "split-central-dfu",
        &format!(
            "{MINIMAL_KEYBOARD_TOML}\n{}",
            r#"
[split]
connection = "serial"

[split.central]
rows = 1
cols = 2
row_offset = 0
col_offset = 0
[split.central.matrix]
matrix_type = "normal"
row_pins = ["PIN_0"]
col_pins = ["PIN_1"]

[[split.peripheral]]
rows = 1
cols = 1
row_offset = 1
col_offset = 2
[split.peripheral.matrix]
matrix_type = "normal"
row_pins = ["PIN_2"]
col_pins = ["PIN_3"]

[dfu]
led = "PIN_4"
[dfu.external_flash]
driver = "w25q"
flash_size = 8388608
spi = { instance = "SPI0", sck = "PIN_5", mosi = "PIN_6", miso = "PIN_7", cs = "PIN_8" }

[split.central.dfu]
led = "PIN_9"
"#
        ),
    );
    let config = KeyboardTomlConfig::new_from_toml_path(&path);
    std::fs::remove_file(path).ok();

    // Central: own [split.central.dfu] completely replaces the global one.
    let central = config.split_side_dfu(None).unwrap().unwrap();
    assert_eq!(central.led.map(|l| l.pin), Some("PIN_9".into()));
    assert!(
        central.external_flash.is_none(),
        "central's own [split.central.dfu] must drop the external flash"
    );

    // Peripheral: no own section, falls back to the global [dfu].
    let peripheral = config.split_side_dfu(Some(0)).unwrap().unwrap();
    assert_eq!(peripheral.led.map(|l| l.pin), Some("PIN_4".into()));
    assert!(
        peripheral.external_flash.is_some(),
        "peripheral should keep the global external flash"
    );
}

#[test]
fn split_boards_take_their_own_charger_pins() {
    let path = write_temp_keyboard_toml(
        "split-charge-state",
        r#"
[keyboard]
name = "Battery test"
vendor_id = 1
product_id = 1
chip = "nrf52840"
[layout]
rows = 1
cols = 2
[ble]
enabled = true
[split]
connection = "ble"
[split.central]
rows = 1
cols = 1
row_offset = 0
col_offset = 0
matrix = { row_pins = ["P0_01"], col_pins = ["P0_02"] }
[split.central.battery]
charge_state = { pin = "P1_08", low_active = true }
charge_led = { pin = "P0_13", low_active = false }
[[split.peripheral]]
rows = 1
cols = 1
row_offset = 0
col_offset = 1
matrix = { row_pins = ["P0_01"], col_pins = ["P0_02"] }
[split.peripheral.battery]
charge_state = { pin = "P0_07", low_active = false }
charge_led = { pin = "P0_14", low_active = true }
"#,
    );
    let hardware = KeyboardTomlConfig::new_from_toml_path(&path).hardware();
    std::fs::remove_file(path).ok();
    let hardware = hardware.unwrap();

    for (battery, state_pin, state_low, led_pin, led_low) in [
        (&hardware.battery, "P1_08", true, "P0_13", false),
        (&hardware.peripheral_batteries[0], "P0_07", false, "P0_14", true),
    ] {
        let state = battery.charge_state.as_ref().unwrap();
        let led = battery.charge_led.as_ref().unwrap();
        assert_eq!((state.pin.as_str(), state.low_active), (state_pin, state_low));
        assert_eq!((led.pin.as_str(), led.low_active), (led_pin, led_low));
    }
}

#[test]
fn charge_led_requires_a_local_battery_source() {
    let path = write_temp_keyboard_toml(
        "led-without-source",
        &format!(
            r#"{}
[battery]
charge_led = {{ pin = "P0_21", low_active = false }}
"#,
            MINIMAL_KEYBOARD_TOML.replace("rp2040", "nrf52840")
        ),
    );
    let result = KeyboardTomlConfig::new_from_toml_path(&path).hardware();
    std::fs::remove_file(path).ok();
    assert!(
        result
            .err()
            .unwrap()
            .contains("charge_led requires battery_adc_pin or charge_state")
    );
}

#[test]
fn incomplete_or_ambiguous_battery_tables_are_rejected() {
    for table in [
        "adc_divider_total = 2",
        "charge_led = { pin = \"PIN_5\", low_active = true }",
        "battery_adc_pin = \"vddh\"",
    ] {
        let path = write_temp_keyboard_toml(
            "bad-battery-table",
            &format!("{MINIMAL_KEYBOARD_TOML}\n[battery]\n{table}"),
        );
        assert!(KeyboardTomlConfig::new_from_toml_path(&path).hardware().is_err());
        std::fs::remove_file(path).ok();
    }
}

#[test]
fn layout_hand_aliases_resolve_keymap_and_geometry() {
    for (aliases, hand) in [("L LH Left", 'L'), ("R RH Right", 'R'), ("* Bilateral", '*')] {
        for alias in aliases.split_whitespace() {
            for name in [alias.to_string(), alias.to_lowercase(), alias.to_uppercase()] {
                let config: KeyboardTomlConfig = toml::from_str(&format!(
                    "{MINIMAL_KEYBOARD_TOML}\nmap = \"(0,0,{name},@2u)\"\n[keymap]\nlayers = 1"
                ))
                .unwrap();
                let keymap = config.keymap().unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(keymap.key_info[0][0].hand, hand, "{name}");
                assert!(!config.layout().unwrap().blob.is_empty(), "{name}");
            }
        }
    }
}
