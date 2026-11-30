use adc::expand_adc_device;
use battery::expand_battery_devices;
use encoder::expand_encoder_device;
use iqs5xx::expand_iqs5xx_device;
use pmw33xx::expand_pmw33xx_device;
use pmw3610::expand_pmw3610_device;
use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use rmk_config::PointingAccelerationConfig;
use rmk_config::resolved::Hardware;
use rmk_config::resolved::hardware::{BoardConfig, ChipSeries, InputDeviceConfig, JoystickConfig};

pub(crate) mod adc;
pub(crate) mod battery;
pub(crate) mod encoder;
pub(crate) mod iqs5xx;
pub(crate) mod pmw33xx;
pub(crate) mod pmw3610;

/// Initializer struct for input devices
pub(crate) struct Initializer {
    pub(crate) initializer: TokenStream,
    pub(crate) var_name: Ident,
}

/// Expands an `acceleration` or `scroll_acceleration` table from `keyboard.toml` into a `PointerAcceleration`.
pub(crate) fn expand_pointing_acceleration(
    acceleration: &Option<PointingAccelerationConfig>,
) -> TokenStream {
    match acceleration {
        Some(PointingAccelerationConfig { from, max }) => quote! {
            Some(::rmk::input_device::pointing::PointerAcceleration {
                from_counts_per_s: #from,
                max_percent: #max,
            })
        },
        None => quote! { None },
    }
}

/// Expands the input device configuration.
/// Returns a tuple containing: (device_and_processors_initialization, devices, processors)
pub(crate) fn expand_input_device_config(
    hardware: &Hardware,
) -> (TokenStream, Vec<TokenStream>, Vec<TokenStream>) {
    let mut initialization = TokenStream::new();
    let mut devices = Vec::new();
    let mut processors = Vec::new();

    let board = &hardware.board;
    let chip = &hardware.chip;
    let battery = &hardware.battery;
    let (input_device, peripherals) = match board {
        BoardConfig::UniBody(board) => (board.input_device.clone(), &[][..]),
        BoardConfig::Split(split) => (
            split.central.input_device.clone().unwrap_or_default(),
            split.peripheral.as_slice(),
        ),
    };
    let joysticks = input_device.joystick.as_deref().unwrap_or_default();
    let adc_device = expand_adc_device(joysticks, battery.adc.as_ref(), &chip.series);
    let (battery_devices, battery_processors) = expand_battery_devices(chip, battery);

    for initializer in adc_device.into_iter().chain(battery_devices) {
        initialization.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    if chip.series == ChipSeries::Nrf52 {
        let peripheral_joysticks = peripherals
            .iter()
            .filter_map(|board| board.input_device.as_ref()?.joystick.as_deref())
            .map(|joysticks| (joysticks, true));
        for (board_joysticks, is_peripheral) in
            std::iter::once((joysticks, false)).chain(peripheral_joysticks)
        {
            for (index, joystick) in board_joysticks.iter().enumerate() {
                let device_id = joystick.device_id(index);
                let JoystickConfig {
                    name,
                    transform,
                    bias,
                    resolution,
                    ..
                } = joystick;
                let processor = if is_peripheral {
                    format_ident!("peripheral_joystick_processor_id{}", device_id)
                } else {
                    format_ident!("joystick_processor_{}", name)
                };
                initialization.extend(quote! {
                    let mut #processor = rmk::input_device::joystick::JoystickProcessor::new(
                        #device_id, [#([#(#transform),*]),*], [#(#bias),*], #resolution, &keymap,
                    );
                });
                processors.push(quote! { #processor });
            }
        }
    }

    for initializer in battery_processors {
        initialization.extend(initializer.initializer);
        let processor_name = initializer.var_name;
        processors.push(quote! { #processor_name });
    }

    // generate encoder configuration
    let (device_initializer, processor_initializer) =
        expand_encoder_device(0, input_device.encoder.unwrap_or_default(), chip);
    for initializer in device_initializer {
        initialization.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    for initializer in processor_initializer {
        initialization.extend(initializer.initializer);
        let processor_name = initializer.var_name;
        processors.push(quote! { #processor_name });
    }

    // generate PMW3610 configuration
    let (pmw3610_device_initializers, pmw3610_processor_initializers) =
        expand_pmw3610_device(input_device.pmw3610.unwrap_or_default(), chip);

    for initializer in pmw3610_device_initializers {
        initialization.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    for initializer in pmw3610_processor_initializers {
        initialization.extend(initializer.initializer);
        let processor_name = initializer.var_name;
        processors.push(quote! { #processor_name });
    }

    // For split keyboards, also generate processors for PMW3610 devices on peripherals
    // The devices run on peripherals, but processors need to run on central to handle the events
    if let BoardConfig::Split(split_config) = board {
        for peripheral in &split_config.peripheral {
            let peripheral_pmw3610_config = peripheral
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .pmw3610
                .unwrap_or(Vec::new());

            // Only generate processors (not devices) for peripheral PMW3610
            let (_, peripheral_pmw3610_processors) =
                expand_pmw3610_device(peripheral_pmw3610_config, chip);

            for initializer in peripheral_pmw3610_processors {
                initialization.extend(initializer.initializer);
                let processor_name = initializer.var_name;
                processors.push(quote! { #processor_name });
            }
        }
    }

    // generate PMW33xx configuration
    let (pmw33xx_device_initializers, pmw33xx_processor_initializers) =
        expand_pmw33xx_device(input_device.pmw33xx.unwrap_or_default(), chip);

    for initializer in pmw33xx_device_initializers {
        initialization.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    for initializer in pmw33xx_processor_initializers {
        initialization.extend(initializer.initializer);
        let processor_name = initializer.var_name;
        processors.push(quote! { #processor_name });
    }

    // For split keyboards, also generate processors for PMW33xx devices on peripherals
    // The devices run on peripherals, but processors need to run on central to handle the events
    if let BoardConfig::Split(split_config) = board {
        for peripheral in &split_config.peripheral {
            let peripheral_pmw33xx_config = peripheral
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .pmw33xx
                .unwrap_or(Vec::new());

            // Only generate processors (not devices) for peripheral PMW33xx
            let (_, peripheral_pmw33xx_processors) =
                expand_pmw33xx_device(peripheral_pmw33xx_config, chip);

            for initializer in peripheral_pmw33xx_processors {
                initialization.extend(initializer.initializer);
                let processor_name = initializer.var_name;
                processors.push(quote! { #processor_name });
            }
        }
    }

    // generate IQS5xx configuration
    let (iqs5xx_device_initializers, iqs5xx_processor_initializers) =
        expand_iqs5xx_device(input_device.iqs5xx.unwrap_or_default(), chip);

    for initializer in iqs5xx_device_initializers {
        initialization.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    for initializer in iqs5xx_processor_initializers {
        initialization.extend(initializer.initializer);
        let processor_name = initializer.var_name;
        processors.push(quote! { #processor_name });
    }

    // For split keyboards, also generate processors for IQS5xx devices on peripherals
    // The devices run on peripherals, but processors need to run on central to handle the events
    if let BoardConfig::Split(split_config) = board {
        for peripheral in &split_config.peripheral {
            let peripheral_iqs5xx_config = peripheral
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .iqs5xx
                .unwrap_or(Vec::new());

            // Only generate processors (not devices) for peripheral IQS5xx
            let (_, peripheral_iqs5xx_processors) =
                expand_iqs5xx_device(peripheral_iqs5xx_config, chip);

            for initializer in peripheral_iqs5xx_processors {
                initialization.extend(initializer.initializer);
                let processor_name = initializer.var_name;
                processors.push(quote! { #processor_name });
            }
        }
    }

    (initialization, devices, processors)
}

#[cfg(all(test, feature = "_simulator"))]
mod tests {
    use rmk_config::KeyboardTomlConfig;

    use super::*;
    use crate::codegen::split::peripheral::expand_peripheral_input_device_config;

    const SPLIT_EXAMPLE: &str =
        include_str!("../../../../examples/use_config/nrf52840_ble_split/keyboard.toml");
    const JOYSTICKS: &str = r#"
[split.central.input_device]
joystick = [
    { name = "stick", id = 7, pin_x = "P0_02", pin_y = "P0_03", pin_z = "_", transform = [[80, 0], [0, 80]], bias = [200, 300], resolution = 4 },
]

[split.peripheral.input_device]
joystick = [
    { name = "stick", pin_x = "P0_31", pin_y = "P0_29", pin_z = "_", transform = [[0, -40], [20, 0]], bias = [30368, 28768], resolution = 8 },
    { name = "other", pin_x = "P0_02", pin_y = "P0_03", pin_z = "_", transform = [[40, 0], [0, 60]], bias = [28000, 30000], resolution = 5 },
]
"#;

    #[test]
    fn peripheral_joysticks_use_central_processors() {
        let config: KeyboardTomlConfig =
            toml::from_str(&format!("{SPLIT_EXAMPLE}{JOYSTICKS}")).unwrap();
        let hardware = config.hardware().unwrap();
        let (central, _, processors) = expand_input_device_config(&hardware);
        let joystick_processors: std::collections::HashSet<_> = processors
            .iter()
            .map(ToString::to_string)
            .filter(|name| name.contains("joystick_processor"))
            .collect();
        assert_eq!(joystick_processors.len(), 3);
        let central = central.to_string();
        assert_eq!(central.matches("JoystickProcessor :: new").count(), 3);
        for id in [7u8, 0, 1] {
            assert!(central.contains(&format!("JoystickProcessor :: new ({id}u8 ,")));
        }
        assert!(central.contains(
            &quote! {
                JoystickProcessor::new(0u8, [[0i16, -40i16], [20i16, 0i16]], [30368i16, 28768i16], 8u16, &keymap,)
            }
            .to_string()
        ));
        assert!(!central.contains("P0_31"));

        let (peripheral, _, processors) = expand_peripheral_input_device_config(0, &hardware);
        let peripheral = peripheral.to_string();
        assert!(peripheral.contains("P0_31"));
        assert!(peripheral.contains(&quote! { [0u8, 0u8, 1u8] }.to_string()));
        assert!(!peripheral.contains("JoystickProcessor"));
        assert!(
            processors
                .iter()
                .all(|name| !name.to_string().contains("joystick_processor"))
        );
    }

    #[test]
    fn reserves_a_pointing_subscriber_for_each_joystick_across_the_split() {
        let subscribers = |source: &str| {
            let config: KeyboardTomlConfig = toml::from_str(source).unwrap();
            config
                .build_constants(&["split", "_ble"])
                .unwrap()
                .events
                .into_iter()
                .find(|event| event.name == "pointing")
                .unwrap()
                .subs
        };
        assert_eq!(
            subscribers(&format!("{SPLIT_EXAMPLE}{JOYSTICKS}")),
            subscribers(SPLIT_EXAMPLE) + 3
        );
    }
}
