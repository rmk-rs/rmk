use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, quote};
use rmk_config::DcdcReg0Voltage;
use rmk_config::resolved::Hardware;
use rmk_config::resolved::hardware::{BoardConfig, ChipModel, ChipSeries, CommunicationConfig};
use syn::{ItemFn, ItemMod};

use crate::codegen::override_helper::{Overwritten, find_overwritten};

/// Expand chip initialization code
///
/// If `peripheral_id` is `None`, it means that the chip initialization is for the central.
/// Otherwise, the `peripheral_id` is the index of the peripheral.
pub(crate) fn expand_chip_init(
    hardware: &Hardware,
    peripheral_id: Option<usize>,
    item_mod: &ItemMod,
) -> TokenStream2 {
    if let Some((_, items)) = &item_mod.content {
        items
            .iter()
            .find_map(|item| {
                if let syn::Item::Fn(item_fn) = &item
                    && let Some(Ok(overwritten)) = find_overwritten(item_fn)
                {
                    match overwritten {
                        Overwritten::ChipConfig => {
                            return Some(override_chip_config(&hardware.chip, item_fn));
                        }
                        Overwritten::ChipInit => {
                            // Override the whole chip initialization
                            let stmts = &item_fn.block.stmts;
                            return Some(quote! { #(#stmts)* });
                        }
                        _ => (),
                    }
                }
                None
            })
            .unwrap_or(chip_init_default(hardware, peripheral_id))
    } else {
        chip_init_default(hardware, peripheral_id)
    }
}

// Default implementations of chip initialization
pub(crate) fn chip_init_default(hardware: &Hardware, peripheral_id: Option<usize>) -> TokenStream2 {
    let chip = &hardware.chip;
    let communication = &hardware.communication;
    let peri_num = hardware.board.get_num_peripheral();
    let (central_links, peripheral_links) = if peripheral_id.is_some() {
        (0, quote! { 1 })
    } else {
        (peri_num, quote! { ::rmk::ble::NUM_HOST_LINKS })
    };
    let is_peripheral_not_ble = if peripheral_id.is_some() {
        match &hardware.board {
            BoardConfig::Split(split) => split.connection != rmk_config::SplitConnection::Ble,
            _ => false,
        }
    } else {
        false
    };

    match chip.series {
        ChipSeries::Stm32 => quote! {
                let config = ::embassy_stm32::Config::default();
                let mut p = ::embassy_stm32::init(config);
        },
        ChipSeries::Nrf52 => {
            let chip_cfg = &hardware.chip_config;
            let reg1_enabled = chip_cfg.dcdc_reg1;
            let dcdc_config = if chip.chip == "nrf52840" {
                let reg0_enabled = chip_cfg.dcdc_reg0;
                let (reg0_voltage, reg0_voltage_str) = match chip_cfg.dcdc_reg0_voltage {
                    Some(DcdcReg0Voltage::V1_8) => {
                        (quote! { ::embassy_nrf::config::Reg0Voltage::_1V8 }, "1V8")
                    }
                    _ => (quote! { ::embassy_nrf::config::Reg0Voltage::_3V3 }, "3V3"),
                };
                quote! {
                    config.dcdc.reg0_voltage = Some(#reg0_voltage);
                    config.dcdc.reg0 = #reg0_enabled;
                    config.dcdc.reg1 = #reg1_enabled;
                    ::defmt::info!("DCDC config: reg0_voltage={}, reg0={}, reg1={}", #reg0_voltage_str, #reg0_enabled, #reg1_enabled);
                }
            } else if chip.chip == "nrf52833" {
                // No DC/DC switch for REG0 on this part, but its output voltage is the same
                // UICR.REGOUT0 setting as on the nRF52840. Left untouched unless configured.
                let reg0_voltage = match chip_cfg.dcdc_reg0_voltage {
                    Some(DcdcReg0Voltage::V1_8) => quote! {
                        config.dcdc.reg0_voltage = Some(::embassy_nrf::config::Reg0Voltage::_1V8);
                    },
                    Some(DcdcReg0Voltage::V3_3) => quote! {
                        config.dcdc.reg0_voltage = Some(::embassy_nrf::config::Reg0Voltage::_3V3);
                    },
                    None => quote! {},
                };
                quote! {
                    config.dcdc.reg1 = #reg1_enabled;
                    #reg0_voltage
                    ::defmt::info!("DCDC config: reg1={}", #reg1_enabled);
                }
            } else {
                quote! {}
            };
            let ble_addr = get_ble_addr(hardware, peripheral_id);
            let ble_init = match &communication {
                // we skip ble_init if peripheral is not ble
                _ if is_peripheral_not_ble => quote! {},

                CommunicationConfig::Ble(_) | CommunicationConfig::Both(_, _) => quote! {
                    // Initialize nrf-sdc and ble stack
                    let mpsl_p = ::nrf_sdc::mpsl::Peripherals::new(p.RTC0, p.TIMER0, p.TEMP, p.PPI_CH19, p.PPI_CH30, p.PPI_CH31);
                    let lfclk_cfg = ::nrf_sdc::mpsl::raw::mpsl_clock_lfclk_cfg_t {
                        source: ::nrf_sdc::mpsl::raw::MPSL_CLOCK_LF_SRC_RC as u8,
                        rc_ctiv: ::nrf_sdc::mpsl::raw::MPSL_RECOMMENDED_RC_CTIV as u8,
                        rc_temp_ctiv: ::nrf_sdc::mpsl::raw::MPSL_RECOMMENDED_RC_TEMP_CTIV as u8,
                        // nRF52 LFRC is +/-500 ppm after calibration (PS 5.4.4.4); the 250 ppm
                        // MPSL default understates it and narrows the receive window on the peer.
                        accuracy_ppm: 500,
                        skip_wait_lfclk_started: ::nrf_sdc::mpsl::raw::MPSL_DEFAULT_SKIP_WAIT_LFCLK_STARTED != 0,
                    };
                    static MPSL: ::static_cell::StaticCell<::nrf_sdc::mpsl::MultiprotocolServiceLayer> = ::static_cell::StaticCell::new();
                    static SESSION_MEM: ::static_cell::StaticCell<::nrf_sdc::mpsl::SessionMem<1>> = ::static_cell::StaticCell::new();
                    let mpsl = MPSL.init(::defmt::unwrap!(::nrf_sdc::mpsl::MultiprotocolServiceLayer::with_timeslots(
                        mpsl_p,
                        Irqs,
                        lfclk_cfg,
                        SESSION_MEM.init(::nrf_sdc::mpsl::SessionMem::new())
                    )));
                    spawner.spawn(mpsl_task(&*mpsl).unwrap());
                    let sdc_p = ::nrf_sdc::Peripherals::new(
                        p.PPI_CH17, p.PPI_CH18, p.PPI_CH20, p.PPI_CH21, p.PPI_CH22, p.PPI_CH23, p.PPI_CH24, p.PPI_CH25, p.PPI_CH26,
                        p.PPI_CH27, p.PPI_CH28, p.PPI_CH29,
                    );
                    let mut rng = ::embassy_nrf::rng::Rng::new(p.RNG, Irqs);
                    let mut sdc_mem = ::nrf_sdc::Mem::<{ ::rmk::ble::calculate_sdc_memory_size(#central_links, #peripheral_links, SDC_PACKET_SIZE, SDC_TX_BUFFERS, SDC_RX_BUFFERS) }>::new();
                    let ble_controller = ::defmt::unwrap!(build_sdc(sdc_p, &mut rng, &*mpsl, &mut sdc_mem));
                    let ble_addr = #ble_addr;
                },
                _ => quote! {},
            };
            let anomaly_init = nrf52840_anomaly_init(chip);
            let icache_init = nrf52_icache_init(chip);
            quote! {
                use embassy_nrf::interrupt::InterruptExt;
                let mut config = ::embassy_nrf::config::Config::default();
                #dcdc_config
                let p = ::embassy_nrf::init(config);
                #anomaly_init
                #icache_init
                #ble_init
            }
        }
        ChipSeries::Rp2040 => {
            let ble_addr = get_ble_addr(hardware, peripheral_id);
            if communication.ble_enabled() {
                quote! {
                    let config = ::embassy_rp::config::Config::default();
                    #[allow(unused_mut)]
                    let mut p = ::embassy_rp::init(config);

                    #[cfg(feature = "skip-cyw43-firmware")]
                    let (fw, clm, btfw, nvram) = {
                        static EMPTY: &::cyw43::Aligned<::cyw43::A4, [u8]> = &::cyw43::Aligned([0u8; 0]);
                        (EMPTY, &[] as &[u8], EMPTY, EMPTY)
                    };

                    #[cfg(not(feature = "skip-cyw43-firmware"))]
                    let (fw, clm, btfw, nvram) = {
                        // IMPORTANT
                        //
                        // Download and make sure these files from https://github.com/embassy-rs/embassy/tree/main/cyw43-firmware
                        // are available in `./examples/rp-pico-w`. (should be automatic)
                        //
                        // IMPORTANT
                        let fw = ::cyw43::aligned_bytes!("../cyw43-firmware/43439A0.bin");
                        let clm = ::cyw43::aligned_bytes!("../cyw43-firmware/43439A0_clm.bin");
                        let btfw = ::cyw43::aligned_bytes!("../cyw43-firmware/43439A0_btfw.bin");
                        let nvram = ::cyw43::aligned_bytes!("../cyw43-firmware/nvram_rp2040.bin");
                        (fw, clm, btfw, nvram)
                    };

                    let pwr = ::embassy_rp::gpio::Output::new(p.PIN_23, ::embassy_rp::gpio::Level::Low);
                    let cs = ::embassy_rp::gpio::Output::new(p.PIN_25, ::embassy_rp::gpio::Level::High);
                    let mut pio = ::embassy_rp::pio::Pio::new(p.PIO0, Irqs);
                    let spi = ::cyw43_pio::PioSpi::new(
                        &mut pio.common,
                        pio.sm0,
                        ::cyw43_pio::DEFAULT_CLOCK_DIVIDER,
                        pio.irq0,
                        cs,
                        p.PIN_24,
                        p.PIN_29,
                        ::embassy_rp::dma::Channel::new(p.DMA_CH0, Irqs),
                        ::embassy_rp::dma::Channel::new(p.DMA_CH2, Irqs),
                    );

                    static STATE: ::static_cell::StaticCell<::cyw43::State> = ::static_cell::StaticCell::new();
                    let state = STATE.init(::cyw43::State::new());
                    let (_net_device, bt_device, mut control, runner) = ::cyw43::new_with_bluetooth(state, pwr, spi, fw, btfw, nvram).await;
                    spawner.spawn(cyw43_task(runner).unwrap());
                    control.init(clm, ::cyw43::Config::default()).await;

                    let ble_controller: ::bt_hci::controller::ExternalController<_, 10> = ::bt_hci::controller::ExternalController::new(bt_device);
                    let ble_addr = #ble_addr;
                }
            } else {
                quote! {
                    let config = ::embassy_rp::config::Config::default();
                    #[allow(unused_mut)]
                    let mut p = ::embassy_rp::init(config);
                }
            }
        }
        ChipSeries::Esp32 => {
            let ble_init = if communication.ble_enabled() && !is_peripheral_not_ble {
                let ble_addr = get_ble_addr(hardware, peripheral_id);
                let battery = match peripheral_id {
                    Some(id) => &hardware.peripheral_batteries[id],
                    None => &hardware.battery,
                };
                // TrngSource and the battery ADC reader both consume ADC1.
                let trng_init = if battery.adc.is_none() {
                    quote! { let _trng_source = ::esp_hal::rng::TrngSource::new(p.RNG, p.ADC1); }
                } else {
                    quote! {}
                };
                quote! {
                    #trng_init
                    const BLE_CAPACITY: u8 = ::rmk::ble::calculate_esp_ble_capacity(#central_links, #peripheral_links);
                    let ble_config = ::esp_radio::ble::Config::default().with_max_connections(BLE_CAPACITY.into());
                    let connector = ::esp_radio::ble::controller::BleConnector::new(p.BT, ble_config).unwrap();
                    let ble_controller: ::bt_hci::controller::ExternalController<_, 64> = ::bt_hci::controller::ExternalController::new(connector);
                    let ble_addr = #ble_addr;
                }
            } else {
                quote! {}
            };
            quote! {
                ::esp_println::logger::init_logger_from_env();
                let p = ::esp_hal::init(::esp_hal::Config::default().with_cpu_clock(::esp_hal::clock::CpuClock::max()));
                ::esp_alloc::heap_allocator!(size: 72 * 1024);
                let timg0 = ::esp_hal::timer::timg::TimerGroup::new(p.TIMG0);
                ::esp_rtos::start(timg0.timer0);
                #ble_init
            }
        }
    }
}

fn override_chip_config(chip: &ChipModel, item_fn: &ItemFn) -> TokenStream2 {
    let initialization = item_fn.block.to_token_stream();
    let mut initialization_tokens = quote! {
        let config = #initialization;
    };
    match chip.series {
        ChipSeries::Stm32 => initialization_tokens.extend(quote! {
            let mut p = ::embassy_stm32::init(config);
        }),
        ChipSeries::Nrf52 => {
            let anomaly_init = nrf52840_anomaly_init(chip);
            let icache_init = nrf52_icache_init(chip);
            initialization_tokens.extend(quote! {
                let mut p = ::embassy_nrf::init(config);
                #anomaly_init
                #icache_init
            });
        }
        ChipSeries::Rp2040 => initialization_tokens.extend(quote! {
            let mut p = ::embassy_rp::init(config);
        }),
        ChipSeries::Esp32 => initialization_tokens.extend(quote! {
            let p = ::esp_hal::init(::esp_hal::Config::default().with_cpu_clock(::esp_hal::clock::CpuClock::max()));
        }),
    }

    initialization_tokens
}

/// Apply the nRF52840 anomaly workarounds that must run once after reset, before any DMA starts.
fn nrf52840_anomaly_init(chip: &ChipModel) -> TokenStream2 {
    if chip.chip == "nrf52840" {
        quote! {
            // Anomaly 246: a CPU access to a RAM block that a DMA is accessing can leave System ON idle drawing about
            // 350 uA more. The workaround adds up to 40 uA while the 16 MHz clock runs.
            unsafe { (0x4007_AC84 as *mut u32).write_volatile(2) };
        }
    } else {
        quote! {}
    }
}

/// Enable the flash instruction cache on the nRF52 chips that have one.
///
/// The cache is off after reset. Without it, code running from flash waits on flash reads and
/// execution time depends on code placement (e.g. a 2-instruction delay loop takes 3 or 7 cycles
/// per iteration on nRF52840). Zephyr enables it by default (`CONFIG_NRF_ENABLE_ICACHE`).
fn nrf52_icache_init(chip: &ChipModel) -> TokenStream2 {
    if matches!(chip.chip.as_str(), "nrf52840" | "nrf52833" | "nrf52832") {
        quote! {
            ::embassy_nrf::pac::NVMC.icachecnf().write(|w| w.set_cacheen(true));
        }
    } else {
        quote! {}
    }
}

fn get_ble_addr(hardware: &Hardware, peripheral_id: Option<usize>) -> TokenStream2 {
    if hardware.chip.series == ChipSeries::Nrf52 {
        quote! {
            {
                let ficr = ::embassy_nrf::pac::FICR;
                let high = u64::from(ficr.deviceid(1).read());
                let addr = high << 32 | u64::from(ficr.deviceid(0).read());
                let addr = addr | 0x0000_c000_0000_0000;
                let ble_addr = addr.to_le_bytes()[..6].try_into().expect("Failed to read BLE address from FICR");
                ble_addr
            }
        }
    } else {
        // Check whether the address is set in the keyboard.toml, if not, use the default address
        let addr = match &hardware.board {
            BoardConfig::Split(split) => {
                match peripheral_id {
                    Some(id) => {
                        // Split peripheral
                        // The 4th byte is the peripheral index to make sure that the BLE address for each peripheral is different
                        let default_addr = [0x7e, 0xfe, 0x73, id as u8, 0x66, 0xe3];
                        split
                            .peripheral
                            .get(id)
                            .unwrap_or_else(|| panic!("There's no config for peripheral {}", id))
                            .ble_addr
                            .unwrap_or(default_addr)
                    }
                    None => {
                        // Split central
                        let default_addr = [0x18, 0xe2, 0x21, 0x80, 0xc0, 0xc7];
                        split.central.ble_addr.unwrap_or(default_addr)
                    }
                }
            }
            // TODO: allow user to set the BLE address for uni-body keyboards
            BoardConfig::UniBody(_uni_body) => [0x18, 0xe2, 0x21, 0x80, 0xc0, 0xc7],
        };
        quote! {
            [
                #(#addr),*
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use quote::quote;
    use rmk_config::KeyboardTomlConfig;

    use super::chip_init_default;

    #[test]
    fn esp_usb_init_does_not_require_radio_or_consume_rng_adc() {
        for chip in ["esp32s3", "esp32s31"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../examples/use_config/{chip}_ble/keyboard.toml"));
            let mut hardware = KeyboardTomlConfig::new_from_toml_path(&path)
                .hardware()
                .unwrap();
            hardware.communication =
                super::CommunicationConfig::Usb(hardware.communication.get_usb_info().unwrap());
            let generated = chip_init_default(&hardware, None).to_string();
            assert!(generated.contains("esp_hal :: init"));
            assert!(generated.contains("esp_rtos :: start"));
            for ble_only in [
                "esp_radio",
                "bt_hci",
                "ble_controller",
                "ble_addr",
                "TrngSource",
                "p . BT",
                "p . ADC1",
                "p . RNG",
            ] {
                assert!(
                    !generated.contains(ble_only),
                    "unexpected {ble_only} in {chip} USB init"
                );
            }
        }
    }

    #[test]
    fn esp_ble_init_preserves_controller_and_battery_adc_ownership() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/use_config/esp32_ble_split/keyboard.toml");
        let mut hardware = KeyboardTomlConfig::new_from_toml_path(&path)
            .hardware()
            .unwrap();
        for side in [None, Some(0)] {
            let generated = chip_init_default(&hardware, side).to_string();
            assert!(generated.contains("BleConnector :: new"));
            assert!(generated.contains("ExternalController"));
            let battery = match side {
                Some(id) => &hardware.peripheral_batteries[id],
                None => &hardware.battery,
            };
            assert_eq!(generated.contains("TrngSource"), battery.adc.is_none());
        }
        let super::BoardConfig::Split(split) = &mut hardware.board else {
            panic!("expected split fixture");
        };
        split.connection = rmk_config::SplitConnection::Serial;
        let peripheral = chip_init_default(&hardware, Some(0)).to_string();
        assert!(!peripheral.contains("esp_radio"));
        assert!(!peripheral.contains("TrngSource"));
        assert!(peripheral.contains("esp_rtos :: start"));
        let central = chip_init_default(&hardware, None).to_string();
        assert!(central.contains("BleConnector :: new"));
    }

    /// The chip init generated for an nRF52833 keyboard whose `[chip.nrf52833]` holds `chip_section`.
    fn nrf52833_chip_init(name: &str, chip_section: &str) -> String {
        let path =
            std::env::temp_dir().join(format!("rmk-macro-{name}-{}.toml", std::process::id()));
        let toml = format!(
            r#"
[keyboard]
name = "REG0 test"
vendor_id = 0x4c4b
product_id = 0x4643
chip = "nrf52833"

[matrix]
row_pins = ["P0_02"]
col_pins = ["P0_03"]

[layout]
rows = 1
cols = 1

[chip.nrf52833]
{chip_section}
"#
        );
        std::fs::write(&path, toml).unwrap();
        let hardware = KeyboardTomlConfig::new_from_toml_path(&path).hardware();
        std::fs::remove_file(&path).ok();
        chip_init_default(&hardware.unwrap_or_else(|e| panic!("{e}")), None).to_string()
    }

    #[test]
    fn nrf52833_writes_the_configured_reg0_voltage() {
        let tokens = nrf52833_chip_init("reg0-3v3", r#"dcdc_reg0_voltage = "3V3""#);
        let expected =
            quote! { config.dcdc.reg0_voltage = Some(::embassy_nrf::config::Reg0Voltage::_3V3); };
        assert!(tokens.contains(&expected.to_string()), "{tokens}");

        let tokens = nrf52833_chip_init("reg0-1v8", r#"dcdc_reg0_voltage = "1V8""#);
        let expected =
            quote! { config.dcdc.reg0_voltage = Some(::embassy_nrf::config::Reg0Voltage::_1V8); };
        assert!(tokens.contains(&expected.to_string()), "{tokens}");
    }

    #[test]
    fn nrf52833_leaves_reg0_alone_unless_configured() {
        let tokens = nrf52833_chip_init("reg0-unset", "dcdc_reg1 = true");
        assert!(!tokens.contains("reg0_voltage"), "{tokens}");
    }
}
