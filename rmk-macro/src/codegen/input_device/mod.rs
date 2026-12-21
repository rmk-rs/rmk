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
use rmk_config::resolved::hardware::{BoardConfig, ChipSeries, InputDeviceConfig};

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
            .filter_map(|board| board.input_device.as_ref()?.joystick.as_deref());
        let joystick_groups = std::iter::once(joysticks).chain(peripheral_joysticks);
        for (group_index, joysticks) in joystick_groups.enumerate() {
            for (index, joystick) in joysticks.iter().enumerate() {
                let device_id = joystick.device_id(index);
                let processor = if group_index == 0 {
                    format_ident!("joystick_processor_{}", joystick.name)
                } else {
                    format_ident!("peripheral_joystick_processor_id{}", device_id)
                };
                let transform = &joystick.transform;
                let bias = &joystick.bias;
                let resolution = joystick.resolution;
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
    let device_initializer =
        expand_encoder_device(0, input_device.encoder.unwrap_or_default(), chip);
    for initializer in device_initializer {
        initialization.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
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
#[test]
fn pointing_processors_follow_mouse_accel_only_when_configured() {
    use rmk_config::resolved::hardware::ChipModel;

    let chip = ChipModel::default();
    for (setting, expected) in [("", false), ("follow_mouse_accel = true", true)] {
        let devices: InputDeviceConfig = toml::from_str(&format!(
            r#"
            [[iqs5xx]]
            name = "pad"
            i2c = {{ instance = "I2C0", sda = "PIN_4", scl = "PIN_5" }}
            {setting}
            [[pmw3610]]
            name = "ball"
            spi = {{ instance = "SPI0", sck = "PIN_2", mosi = "PIN_3", miso = "PIN_3", cs = "PIN_1" }}
            {setting}
            [[pmw33xx]]
            name = "mouse"
            sensor_type = "PMW3360"
            spi = {{ instance = "SPI1", sck = "PIN_10", mosi = "PIN_11", miso = "PIN_12", cs = "PIN_9" }}
            {setting}
            "#
        ))
        .unwrap();
        for (_, processors) in [
            expand_iqs5xx_device(devices.iqs5xx.unwrap(), &chip),
            expand_pmw3610_device(devices.pmw3610.unwrap(), &chip),
            expand_pmw33xx_device(devices.pmw33xx.unwrap(), &chip),
        ] {
            let init = processors[0].initializer.to_string();
            assert!(
                init.contains(&format!("follow_mouse_accel : {expected}")),
                "{init}"
            );
        }
    }
}
