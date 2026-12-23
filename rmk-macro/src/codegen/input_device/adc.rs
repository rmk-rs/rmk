use quote::{format_ident, quote};
use rmk_config::resolved::hardware::{BatteryAdcConfig, ChipSeries, JoystickConfig};

use super::Initializer;

/// Expand the ADC device configuration.
pub(crate) fn expand_adc_device(
    joystick_config: &[JoystickConfig],
    battery_adc: Option<&BatteryAdcConfig>,
    chip_model: &ChipSeries,
) -> Option<Initializer> {
    match chip_model {
        ChipSeries::Nrf52 => {
            let mut channel_cfg = vec![];
            let mut adc_type = vec![];
            let mut event_device_ids: Vec<u8> = vec![];
            let mut default_polling_interval = 30000u16; // default 30s
            let mut light_sleep: Option<u16> = None;
            // TODO: deep sleep

            if let Some(adc) = battery_adc {
                let adc_pin = &adc.pin;
                let adc_pin_def = if adc_pin == "vddh" {
                    quote! {
                        saadc::ChannelConfig::single_ended(saadc::VddhDiv5Input.degrade_saadc())
                    }
                } else {
                    let adc_pin_def = format_ident!("{}", adc_pin);
                    quote! {
                        saadc::ChannelConfig::single_ended(p.#adc_pin_def.degrade_saadc())
                    }
                };
                channel_cfg.push(adc_pin_def);
                adc_type.push(quote! {
                    ::rmk::input_device::adc::AnalogEventType::Battery
                });
                // Battery event slot: device_id unused, fill with 0
                event_device_ids.push(0u8);
            }

            // polling interval with joystick
            if !joystick_config.is_empty() {
                default_polling_interval = 20;
                light_sleep = Some(350);
            }

            for (joy_idx, joystick) in joystick_config.iter().enumerate() {
                event_device_ids.push(joystick.device_id(joy_idx));
                let mut cnt = 0u8;
                for pin in [&joystick.pin_x, &joystick.pin_y, &joystick.pin_z] {
                    if pin == "_" {
                        break;
                    }
                    let adc_pin_def = format_ident!("{}", pin);
                    channel_cfg.push(quote! {
                        saadc::ChannelConfig::single_ended(p.#adc_pin_def.degrade_saadc())
                    });
                    cnt += 1;
                }

                adc_type.push(quote! {
                    ::rmk::input_device::adc::AnalogEventType::Joystick(#cnt)
                });
            }

            if !channel_cfg.is_empty() {
                let light_sleep_option = if let Some(light_sleep_interval) = light_sleep {
                    quote! {Some(Duration::from_millis(#light_sleep_interval as u64))}
                } else {
                    quote! {None}
                };
                Some(Initializer {
                    initializer: quote! {
                        let mut adc_device = {
                        use embassy_time::Duration;
                        use embassy_nrf::saadc::{self, Input as _};
                        ::embassy_nrf::bind_interrupts!(struct SaadcIrqs {
                            SAADC => ::embassy_nrf::saadc::InterruptHandler;
                        });
                        let saadc_config = saadc::Config::default();
                        embassy_nrf::interrupt::SAADC.set_priority(embassy_nrf::interrupt::Priority::P3);

                        let adc = saadc::Saadc::new(p.SAADC, SaadcIrqs, saadc_config, [#(#channel_cfg),*]);
                        adc.calibrate().await;

                        rmk::input_device::adc::NrfAdc::new(
                                adc,
                                [#(#adc_type),*],
                                [#(#event_device_ids),*],
                                Duration::from_millis(#default_polling_interval as u64),
                                #light_sleep_option,
                            )
                        };
                    },
                    var_name: format_ident!("adc_device"),
                })
            } else {
                None
            }
        }
        ChipSeries::Rp2040 => {
            battery_adc.map(|adc| {
                let pin = format_ident!("{}", adc.pin);
                Initializer {
                    initializer: quote! {
                        let mut adc_device = {
                            use ::embassy_rp::adc::{Adc, Channel, Config, InterruptHandler};
                            ::embassy_rp::bind_interrupts!(struct BatteryAdcIrqs {
                                ADC_IRQ_FIFO => InterruptHandler;
                            });
                            let adc = Adc::new(p.ADC, BatteryAdcIrqs, Config::default());
                            let pin = Channel::new_pin(p.#pin, ::embassy_rp::gpio::Pull::None);
                            ::rmk::input_device::adc::rp2040::Rp2040BatteryAdc::new(
                                adc, pin, ::rmk::embassy_time::Duration::from_secs(30),
                            )
                        };
                    },
                    var_name: format_ident!("adc_device"),
                }
            })
        }
        ChipSeries::Esp32 => {
            battery_adc.map(|adc| {
                let pin = format_ident!("{}", adc.pin);
                Initializer {
                    initializer: quote! {
                        let mut adc_device = {
                            use ::esp_hal::analog::adc::{Adc, AdcConfig, AdcCalLine, Attenuation};
                            let mut config = AdcConfig::new();
                            let pin = config.enable_pin_with_cal::<_, AdcCalLine<_>>(p.#pin, Attenuation::_11dB).unwrap();
                            let adc = Adc::new(p.ADC1, config).unwrap().into_async();
                            ::rmk::input_device::adc::esp32::Esp32BatteryAdc::new(
                                adc, pin, ::rmk::embassy_time::Duration::from_secs(30),
                            )
                        };
                    },
                    var_name: format_ident!("adc_device"),
                }
            })
        }
        _ => {
            assert!(
                battery_adc.is_none(),
                "Automatic battery ADC setup is not available for this chip"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use quote::quote;
    use rmk_config::resolved::hardware::{BatteryAdcConfig, ChipSeries};

    use super::expand_adc_device;

    #[test]
    fn esp32_battery_adc_unwraps_pin_and_adc_init() {
        let battery = BatteryAdcConfig {
            pin: "GPIO0".to_string(),
            divider_measured: 1,
            divider_total: 2,
        };
        let generated = expand_adc_device(&[], Some(&battery), &ChipSeries::Esp32)
            .expect("ESP32 battery ADC should expand")
            .initializer
            .to_string();
        assert!(generated.contains(
            &quote! { config.enable_pin_with_cal::<_, AdcCalLine<_>>(p.GPIO0, Attenuation::_11dB).unwrap() }
                .to_string()
        ));
        assert!(
            generated
                .contains(&quote! { Adc::new(p.ADC1, config).unwrap().into_async() }.to_string())
        );
    }
}
