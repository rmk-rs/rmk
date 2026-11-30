use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use rmk_config::SplitConnection;
use rmk_config::resolved::hardware::{
    BoardConfig, ChipModel, ChipSeries, InputDeviceConfig, MatrixType, SplitBoardConfig,
    SplitConfig,
};
use rmk_config::resolved::{Hardware, Host, Identity};
use rmk_types::DEVICE_INFO_STRING_MAX_LEN;
use syn::ItemMod;

use super::central::expand_serial_init;
use crate::codegen::chip::bind_interrupt::{
    expand_external_flash_interrupt, expand_gpio_interrupts,
};
use crate::codegen::chip::chip_init::expand_chip_init;
use crate::codegen::chip::comm::expand_usb_init;
use crate::codegen::chip::flash::{expand_dfu_interface, expand_flash_init};
use crate::codegen::chip::gpio::expand_output_initialization;
use crate::codegen::display::{expand_display_config, expand_display_interrupt};
use crate::codegen::entry::{expand_tasks, join_all_tasks};
use crate::codegen::feature::{get_rmk_features, is_feature_enabled};
use crate::codegen::import::expand_custom_imports;
use crate::codegen::input_device::adc::expand_adc_device;
use crate::codegen::input_device::battery::expand_battery_devices;
use crate::codegen::input_device::encoder::expand_encoder_device;
use crate::codegen::input_device::iqs5xx::{expand_iqs5xx_device, expand_iqs5xx_interrupts};
use crate::codegen::input_device::pmw33xx::expand_pmw33xx_device;
use crate::codegen::input_device::pmw3610::expand_pmw3610_device;
use crate::codegen::keyboard_config::{
    check_serial, expand_device_config, expand_lock_config, expand_vial_config,
    read_keyboard_toml_config,
};
use crate::codegen::matrix::{
    expand_bootmagic_check, expand_matrix_direct_pins, expand_matrix_input_output_pins,
};
use crate::codegen::orchestrator::get_debouncer_type;
use crate::codegen::registered_processor::expand_registered_processor_init;
use crate::codegen::watchdog::expand_watchdog_init;

/// Parse split peripheral mod and generate a valid RMK main function with all needed code
pub(crate) fn parse_split_peripheral_mod(
    id: usize,
    _attr: proc_macro::TokenStream,
    item_mod: ItemMod,
) -> TokenStream2 {
    // Reject invalid `#[Overwritten(...)]` attributes up front instead of
    // silently falling back to the generated defaults (#966)
    if let Some(errors) = crate::codegen::override_helper::validate_overwritten_attrs(&item_mod) {
        return errors;
    }

    let rmk_features = get_rmk_features();
    if !is_feature_enabled(&rmk_features, "split") {
        panic!("\"split\" feature of RMK should be enabled");
    }

    let toml_config = read_keyboard_toml_config();
    let mut hardware = toml_config
        .hardware()
        .expect("failed to resolve hardware config");
    let mut identity = toml_config
        .identity()
        .expect("failed to resolve identity config");
    let dfu = toml_config
        .split_side_dfu(Some(id))
        .expect("failed to resolve split-side dfu config");
    hardware.dfu = dfu;

    let host = toml_config
        .peripheral_host(id)
        .expect("invalid peripheral host config");
    if let Some(protocol) = &host {
        if protocol.rynk_enabled != cfg!(feature = "_rynk")
            || protocol.vial_enabled != cfg!(feature = "_vial")
        {
            panic!("[host] must select the same Vial/Rynk protocol as the rmk Cargo features");
        }
        if !cfg!(feature = "_host_lock") {
            panic!("[split.peripheral.host] requires the host_lock Cargo feature");
        }
        if cfg!(feature = "_no_usb") || hardware.communication.get_usb_info().is_none() {
            panic!("[split.peripheral.host] requires USB support");
        }
        if cfg!(feature = "_dfu") {
            panic!(
                "[split.peripheral.host] is a bootloader entry, and cannot be combined with embassy-boot DFU"
            );
        }
        if !cfg!(feature = "_usb_bootloader") {
            panic!("[split.peripheral.host] requires a supported bootloader feature");
        }
        if let Some(serial) = &mut identity.serial_number {
            *serial = match check_serial(serial, protocol.vial_enabled, protocol.rynk_enabled) {
                Ok((central_id, capacity)) => peripheral_serial_id(central_id, id, capacity),
                Err(error) => return quote! { compile_error!(#error); },
            };
        }
    }

    let main_function = expand_split_peripheral(
        id,
        &identity,
        &hardware,
        item_mod,
        &rmk_features,
        host.as_ref(),
    );

    let bind_interrupts =
        expand_bind_interrupt_for_split_peripheral(&hardware, id, &rmk_features, host.is_some());

    let chip = &hardware.chip;
    let main_function_sig = if chip.series == ChipSeries::Esp32 {
        quote! {
            use esp_alloc as _;
            use esp_backtrace as _;
            ::esp_bootloader_esp_idf::esp_app_desc!();
            #[esp_rtos::main]
            async fn main(_s: ::embassy_executor::Spawner)
        }
    } else {
        quote! {
            use defmt_rtt as _;
            use panic_probe as _;

            #bind_interrupts
            #[::embassy_executor::main]
            async fn main(spawner: ::embassy_executor::Spawner)
        }
    };

    let host_config = host.as_ref().map(|host| {
        let vial = expand_vial_config(host, Some(id));
        let lock = expand_lock_config(host);
        quote! { #vial #lock }
    });
    quote! {
        #host_config
        #main_function_sig {
            // ::defmt::info!("RMK start!");
            #main_function
        }
    }
}

fn peripheral_serial_id(central: &str, index: usize, capacity: usize) -> String {
    let central = if central.is_empty() { "RMK" } else { central };
    // The prefix also distinguishes this ID from the central's on case-insensitive hosts.
    let role = if central.starts_with(['p', 'P']) {
        'q'
    } else {
        'p'
    };
    let prefix = format!("{role}{index:x}-");
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in central.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    let digest = format!("{hash:016x}");
    format!(
        "{prefix}{}",
        &digest[..(capacity - prefix.len()).min(digest.len())]
    )
}

fn expand_bind_interrupt_for_split_peripheral(
    hardware: &Hardware,
    peripheral_id: usize,
    rmk_features: &Option<Vec<String>>,
    host_enabled: bool,
) -> TokenStream2 {
    let chip = &hardware.chip;
    let dfu = hardware.dfu.as_ref();
    let communication = &hardware.communication;

    // External DFU flash SPI interrupt for nRF52 — the peripheral's DFU
    // config can differ from the central's, so this uses the per-side one.
    let ext_flash_spi_interrupt = expand_external_flash_interrupt(&chip.series, dfu);

    let display_interrupt = match &hardware.board {
        BoardConfig::Split(split_config) => {
            if let Some(display_config) = &split_config.peripheral[peripheral_id].display {
                expand_display_interrupt(&chip.series, display_config)
            } else {
                quote! {}
            }
        }
        _ => quote! {},
    };

    let iqs5xx_config_for_irq = match &hardware.board {
        BoardConfig::Split(split_config) => split_config.peripheral[peripheral_id]
            .input_device
            .clone()
            .unwrap_or(InputDeviceConfig::default())
            .iqs5xx
            .unwrap_or(Vec::new()),
        _ => Vec::new(),
    };
    let iqs5xx_interrupt = expand_iqs5xx_interrupts(&chip.series, &iqs5xx_config_for_irq);

    let dfu_enabled = cfg!(feature = "_dfu");
    let usb_log_enabled = is_feature_enabled(rmk_features, "usb_log");
    let usb_enabled = dfu_enabled || usb_log_enabled || host_enabled;
    let BoardConfig::Split(split_config) = &hardware.board else {
        unreachable!("Expected split configuration");
    };
    let peripheral = &split_config.peripheral[peripheral_id];
    let gpio_interrupts = expand_gpio_interrupts(
        chip,
        &peripheral.matrix,
        peripheral.input_device.as_ref(),
        is_feature_enabled(rmk_features, "async_matrix"),
    );

    match chip.series {
        ChipSeries::Nrf52 => {
            let usb_interrupt = if usb_enabled {
                quote! {
                    USBD => ::embassy_nrf::usb::InterruptHandler<::embassy_nrf::peripherals::USBD>;
                }
            } else {
                quote! {}
            };

            // Extract PMW33xx configuration
            let split_config = match &hardware.board {
                BoardConfig::Split(split_config) => split_config,
                _ => panic!("Expected split configuration"),
            };

            let pmw33xx_config = split_config.peripheral[peripheral_id]
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .pmw33xx
                .unwrap_or(Vec::new());

            // Generate SPI interrupts for each sensor
            let mut pmw33xx_spi_interrupts = Vec::new();

            for sensor in &pmw33xx_config {
                let instance_ident = format_ident!("{}", &sensor.spi.instance);

                pmw33xx_spi_interrupts.push(quote! {
                    #instance_ident => spim::InterruptHandler<peripherals::#instance_ident>;
                });
            }

            let pmw33xx_spi_interrupts = if pmw33xx_spi_interrupts.is_empty() {
                quote! {}
            } else {
                quote! {
                    #(#pmw33xx_spi_interrupts)*
                }
            };
            let spim_import = if !pmw33xx_config.is_empty() {
                quote! {
                    use ::embassy_nrf::spim;
                    use embassy_nrf::peripherals;
                }
            } else {
                quote! {}
            };

            if split_config.connection != SplitConnection::Ble {
                let clock_power_handler = usb_enabled.then(|| {
                    quote! {
                        CLOCK_POWER => ::embassy_nrf::usb::vbus_detect::InterruptHandler;
                    }
                });
                return quote! {
                    #spim_import
                    ::embassy_nrf::bind_interrupts!(struct Irqs {
                        #usb_interrupt
                        #gpio_interrupts
                        #clock_power_handler
                        #pmw33xx_spi_interrupts
                        #ext_flash_spi_interrupt
                        #iqs5xx_interrupt
                        #display_interrupt
                    });
                };
            }

            let ble_config = communication.get_ble_config().unwrap();
            let support_subrating = if is_feature_enabled(&get_rmk_features(), "subrating") {
                quote! { .support_connection_subrating_peripheral() }
            } else {
                quote! {}
            };
            let tx_power = if let Some(pwr) = ble_config.default_tx_power {
                quote! { .default_tx_power(#pwr)?  }
            } else {
                quote! {}
            };

            let support_adv = if cfg!(feature = "ext_adv") {
                quote! { .support_ext_adv() }
            } else {
                quote! { .support_adv() }
            };

            let clock_power_handler = if usb_enabled {
                quote! {
                    CLOCK_POWER => ::nrf_sdc::mpsl::ClockInterruptHandler, ::embassy_nrf::usb::vbus_detect::InterruptHandler;
                }
            } else {
                quote! {
                    CLOCK_POWER => ::nrf_sdc::mpsl::ClockInterruptHandler;
                }
            };

            quote! {
                use ::embassy_nrf::bind_interrupts;
                #spim_import
                bind_interrupts!(struct Irqs {
                    #clock_power_handler
                    #usb_interrupt
                    #gpio_interrupts
                    RNG => ::embassy_nrf::rng::InterruptHandler<::embassy_nrf::peripherals::RNG>;
                    EGU0_SWI0 => ::nrf_sdc::mpsl::LowPrioInterruptHandler;
                    RADIO => ::nrf_sdc::mpsl::HighPrioInterruptHandler;
                    TIMER0 => ::nrf_sdc::mpsl::HighPrioInterruptHandler;
                    RTC0 => ::nrf_sdc::mpsl::HighPrioInterruptHandler;
                    #pmw33xx_spi_interrupts
                    #ext_flash_spi_interrupt
                    #iqs5xx_interrupt
                    #display_interrupt
                });

                #[::embassy_executor::task]
                async fn mpsl_task(mpsl: &'static ::nrf_sdc::mpsl::MultiprotocolServiceLayer<'static>) -> ! {
                    mpsl.run().await
                }
                use ::rmk::ble::{SDC_PACKET_SIZE, SDC_RX_BUFFERS, SDC_TX_BUFFERS};
                fn build_sdc<'d, const N: usize>(
                    p: ::nrf_sdc::Peripherals<'d>,
                    rng: &'d mut ::embassy_nrf::rng::Rng<::embassy_nrf::mode::Async>,
                    mpsl: &'d ::nrf_sdc::mpsl::MultiprotocolServiceLayer,
                    mem: &'d mut ::nrf_sdc::Mem<N>,
                ) -> Result<::nrf_sdc::SoftdeviceController<'d>, ::nrf_sdc::Error> {
                    ::nrf_sdc::Builder::new()?
                        #support_adv
                        .support_peripheral()
                        .support_dle_peripheral()
                        .support_phy_update_peripheral()
                        #support_subrating
                        .support_le_2m_phy()
                        #tx_power
                        .central_count(0)?
                        .peripheral_count(1)?
                        .buffer_cfg(SDC_PACKET_SIZE as u16, SDC_PACKET_SIZE as u16, SDC_TX_BUFFERS, SDC_RX_BUFFERS)?
                        .build(p, rng, mpsl, mem)
                }
            }
        }
        ChipSeries::Rp2040 => {
            let usb_int = if usb_enabled {
                quote! { USBCTRL_IRQ => ::embassy_rp::usb::InterruptHandler<::embassy_rp::peripherals::USB>; }
            } else {
                quote! {}
            };
            if communication.ble_enabled() {
                quote! {
                    use ::embassy_rp::bind_interrupts;
                    bind_interrupts!(struct Irqs {
                        #usb_int
                        #gpio_interrupts
                        PIO0_IRQ_0 => ::embassy_rp::pio::InterruptHandler<::embassy_rp::peripherals::PIO0>;
                        DMA_IRQ_0 => ::embassy_rp::dma::InterruptHandler<::embassy_rp::peripherals::DMA_CH0>, ::embassy_rp::dma::InterruptHandler<::embassy_rp::peripherals::DMA_CH1>, ::embassy_rp::dma::InterruptHandler<::embassy_rp::peripherals::DMA_CH2>;
                        #iqs5xx_interrupt
                        #display_interrupt
                    });
                    #[::embassy_executor::task]
                    async fn cyw43_task(runner: ::cyw43::Runner<'static, ::cyw43::SpiBus<::embassy_rp::gpio::Output<'static>, ::cyw43_pio::PioSpi<'static, ::embassy_rp::peripherals::PIO0, 0>>, ::cyw43::Cyw43439>) -> ! {
                        runner.run().await
                    }
                }
            } else if !gpio_interrupts.is_empty()
                || !display_interrupt.is_empty()
                || !iqs5xx_interrupt.is_empty()
                || usb_enabled
            {
                // DFU external SPI flash DMA channels
                let dfu_dma_channels = dfu
                    .and_then(|d| d.external_flash.as_ref())
                    .map(|ext| {
                        let tx = format_ident!(
                            "{}",
                            ext.spi.tx_dma.as_ref().expect("dfu.external_flash.spi.tx_dma is required for RP2040")
                        );
                        let rx = format_ident!(
                            "{}",
                            ext.spi.rx_dma.as_ref().expect("dfu.external_flash.spi.rx_dma is required for RP2040")
                        );
                        quote! {
                            DMA_IRQ_0 => ::embassy_rp::dma::InterruptHandler<::embassy_rp::peripherals::#tx>, ::embassy_rp::dma::InterruptHandler<::embassy_rp::peripherals::#rx>;
                        }
                    })
                    .unwrap_or_default();
                quote! {
                    use ::embassy_rp::bind_interrupts;
                    bind_interrupts!(struct Irqs {
                        #usb_int
                        #gpio_interrupts
                        #dfu_dma_channels
                        #iqs5xx_interrupt
                        #display_interrupt
                    });
                }
            } else {
                quote! {}
            }
        }
        ChipSeries::Stm32 => {
            let usb_int = if usb_enabled {
                communication.get_usb_info().map(|usb_info| {
                    let interrupt_name = format_ident!("{}", usb_info.interrupt_name);
                    let peripheral_name = format_ident!("{}", usb_info.peripheral_name);
                    quote! {
                        #interrupt_name => ::embassy_stm32::usb::InterruptHandler<::embassy_stm32::peripherals::#peripheral_name>;
                    }
                })
            } else {
                None
            };
            if usb_int.is_some()
                || !gpio_interrupts.is_empty()
                || !display_interrupt.is_empty()
                || !iqs5xx_interrupt.is_empty()
            {
                quote! {
                    use ::embassy_stm32::bind_interrupts;
                    bind_interrupts!(struct Irqs {
                        #usb_int
                        #gpio_interrupts
                        #iqs5xx_interrupt
                        #display_interrupt
                    });
                }
            } else {
                quote! {}
            }
        }
        _ => quote! {},
    }
}

fn expand_split_peripheral(
    id: usize,
    identity: &Identity,
    hardware: &Hardware,
    item_mod: ItemMod,
    rmk_features: &Option<Vec<String>>,
    host: Option<&Host>,
) -> TokenStream2 {
    let dfu = hardware.dfu.as_ref();
    // Check whether keyboard.toml contains split section
    let split_config = match &hardware.board {
        BoardConfig::Split(split) => split,
        _ => {
            panic!("No `split` field in `keyboard.toml`");
        }
    };

    let peripheral_config = split_config
        .peripheral
        .get(id)
        .expect("Missing peripheral config");

    // True exactly when the flash init defines `state_partition`/`dfu_partition`.
    let dfu_enabled = cfg!(feature = "_dfu");
    let usb_enabled = dfu_enabled || is_feature_enabled(rmk_features, "usb_log") || host.is_some();

    let imports = expand_custom_imports(&item_mod);
    let mut chip_init = expand_chip_init(hardware, Some(id), &item_mod);
    if usb_enabled {
        chip_init.extend(expand_device_config(identity, hardware));
    }
    if split_config.connection == SplitConnection::Ble {
        // Add storage when using BLE split
        let flash_init = expand_flash_init(hardware, dfu);
        chip_init.extend(quote! {
            #flash_init
            let mut storage = ::rmk::storage::new_storage_without_keymap(storage_partition, storage_config).await;
        });
    } else if dfu_enabled {
        let flash_init = expand_flash_init(hardware, dfu);
        chip_init.extend(quote! { #flash_init });
    }

    let host_init = host.map(|host| {
        let protocol_config = if host.vial_enabled {
            quote! { vial_config: VIAL_CONFIG, }
        } else {
            quote! { lock_config: LOCK_CONFIG, }
        };
        let rows = peripheral_config.rows as u8;
        let cols = peripheral_config.cols as u8;
        let row_offset = peripheral_config.row_offset as u8;
        let col_offset = peripheral_config.col_offset as u8;
        let suffix = format!(" (peripheral {id})");
        let mut name = identity.product_name.as_str();
        if host.rynk_enabled {
            name = &name[..name.floor_char_boundary(DEVICE_INFO_STRING_MAX_LEN - suffix.len())];
        }
        let product_name = format!("{name}{suffix}");
        quote! {
            let keyboard_device_config = ::rmk::config::DeviceConfig {
                product_name: #product_name,
                ..keyboard_device_config
            };
            let peripheral_config = ::rmk::config::RmkConfig {
                device_config: keyboard_device_config,
                #protocol_config
                ..Default::default()
            };
            let peripheral_matrix = ::rmk::host::peripheral::PeripheralMatrix::new(::rmk::split::PeripheralMatrixConfig {
                rows: #rows, cols: #cols, row_offset: #row_offset, col_offset: #col_offset,
            });
        }
    });
    // Run USB independently of the split link.
    let (usb_task_future, dfu_task) = if usb_enabled {
        let usb_init = expand_usb_init(hardware, &item_mod);
        chip_init.extend(usb_init);
        let dfu_task = if dfu_enabled {
            let dfu_interface = expand_dfu_interface(dfu);
            chip_init.extend(quote! { #dfu_interface });
            Some(quote! { dfu_iface.run() })
        } else {
            None
        };
        (
            Some(if host.is_some() {
                quote! { ::rmk::usb::run_peripheral_usb_with_host(driver, peripheral_config, &peripheral_matrix) }
            } else {
                quote! { ::rmk::usb::run_peripheral_usb(driver, keyboard_device_config) }
            }),
            dfu_task,
        )
    } else {
        (None, None)
    };

    // Debouncer config
    let col = peripheral_config.cols;
    let row = peripheral_config.rows;

    // Matrix config
    let async_matrix = is_feature_enabled(rmk_features, "async_matrix");
    let chip = &hardware.chip;
    let mut matrix_config = proc_macro2::TokenStream::new();
    let bootmagic = expand_bootmagic_check(&peripheral_config.matrix);
    let debouncer_type = get_debouncer_type(&peripheral_config.matrix);
    match &peripheral_config.matrix.matrix_type {
        MatrixType::Normal => {
            matrix_config.extend(expand_matrix_input_output_pins(
                chip,
                peripheral_config
                    .matrix
                    .row_pins
                    .clone()
                    .expect("split.peripheral.matrix.row_pins is required"),
                peripheral_config
                    .matrix
                    .col_pins
                    .clone()
                    .expect("split.peripheral.matrix.col_pins is required"),
                peripheral_config.matrix.row2col,
                async_matrix,
            ));
            let col2row = !peripheral_config.matrix.row2col;
            let num_row = peripheral_config.rows;
            let num_col = peripheral_config.cols;

            matrix_config.extend(quote! {
                #bootmagic
                let debouncer = #debouncer_type::new();
                let mut matrix = ::rmk::matrix::Matrix::<_, _, _, #num_row, #num_col, #col2row>::new(row_pins, col_pins, debouncer);
            });
        }
        MatrixType::DirectPin => {
            matrix_config.extend(expand_matrix_direct_pins(
                chip,
                peripheral_config
                    .matrix
                    .direct_pins
                    .clone()
                    .expect("split.peripheral.matrix.direct_pins is required"),
                async_matrix,
                peripheral_config.matrix.direct_pin_low_active,
            ));
            let size = row * col;
            let low_active = peripheral_config.matrix.direct_pin_low_active;

            matrix_config.extend(quote! {
                #bootmagic
                let debouncer = #debouncer_type::new();
                let mut matrix = ::rmk::matrix::direct_pin::DirectPinMatrix::<_, _, #row, #col, #size>::new(direct_pins, debouncer, #low_active);
            });
        }
    }

    let output_config =
        expand_output_initialization(peripheral_config.output.clone().unwrap_or_default(), chip);

    // Get peripheral device and processor configuration
    let (device_initialization, devices, processors) =
        expand_peripheral_input_device_config(id, hardware);

    let needs_keymap = peripheral_config
        .input_device
        .as_ref()
        .map(|input| input.joystick.as_ref().is_some_and(|v| !v.is_empty()))
        .unwrap_or(false);

    // Generate minimal keymap when processors may read from it.
    let keymap_init = if needs_keymap {
        quote! {
            // Create a minimal keymap for processors that may read from it.
            // Peripheral doesn't use keymap for key processing.
            let mut keymap_data = ::rmk::KeymapData::new([[[::rmk::types::action::KeyAction::No; 1]; 1]; 1]);
            let mut behavior_config = ::rmk::config::BehaviorConfig::default();
            let per_key_config = ::rmk::config::PositionalConfig::default();
            let keymap = ::rmk::initialize_keymap(
                &mut keymap_data,
                &mut behavior_config,
                &per_key_config,
            ).await;
        }
    } else {
        quote! {}
    };

    // Add processor support for peripherals
    let (registered_processor_initializers, mut registered_processors) =
        expand_registered_processor_init(hardware, &item_mod);

    // Display configuration for this peripheral
    let display_init = if let Some(display_config) = &peripheral_config.display {
        let (init, processor) = expand_display_config(&chip.series, display_config);
        let processor_initializer = processor.initializer;
        let processor_var = processor.var_name;
        registered_processors.push(quote! { #processor_var.run() });
        quote! {
            #init
            #processor_initializer
        }
    } else {
        quote! {}
    };

    let (watchdog_init, watchdog_task) = expand_watchdog_init(hardware);

    let runnable_import =
        if !registered_processors.is_empty() || watchdog_task.is_some() || dfu_task.is_some() {
            quote! { use ::rmk::core_traits::Runnable; }
        } else {
            quote! {}
        };

    let run_rmk_peripheral = expand_split_peripheral_entry(
        id,
        chip,
        split_config,
        peripheral_config,
        devices,
        processors,
        registered_processors,
        watchdog_task,
        usb_task_future,
        dfu_task,
        host.is_some(),
    );

    quote! {
        #imports
        #runnable_import
        #chip_init
        #registered_processor_initializers
        #matrix_config
        #host_init
        #keymap_init
        #output_config
        #device_initialization
        #display_init
        #watchdog_init
        #run_rmk_peripheral
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_split_peripheral_entry(
    id: usize,
    chip: &ChipModel,
    split_config: &SplitConfig,
    peripheral_config: &SplitBoardConfig,
    devices: Vec<TokenStream2>,
    processors: Vec<TokenStream2>,
    registered_processors: Vec<TokenStream2>,
    watchdog_task: Option<TokenStream2>,
    usb_task_future: Option<TokenStream2>,
    dfu_task: Option<TokenStream2>,
    host_enabled: bool,
) -> TokenStream2 {
    let mut devs = devices;
    if split_config.connection == SplitConnection::Ble {
        devs.push(quote! {storage});
    }
    let matrix_task = if host_enabled {
        quote! { peripheral_matrix.run_matrix(&mut matrix) }
    } else {
        quote! { ::rmk::run_all!(matrix) }
    };
    let device_task = if devs.is_empty() {
        matrix_task
    } else {
        expand_tasks(vec![matrix_task, quote! { ::rmk::run_all!(#(#devs),*) }])
    };

    // Create processor task if there are processors
    let processor_task = if !processors.is_empty() {
        quote! {
            ::rmk::run_all! (
                #(#processors),*
            )
        }
    } else {
        quote! {}
    };

    let mut tasks = vec![device_task];
    let serial_init = match split_config.connection {
        SplitConnection::Ble => {
            let peripheral_run = quote! {
                ::rmk::split::peripheral::run_rmk_split_peripheral(
                    #id,
                    ble_controller,
                    ble_addr,
                )
            };
            // Build task list: device, processor (if any), peripheral, registered_processors, dfu
            if !processors.is_empty() {
                tasks.push(processor_task);
            }
            tasks.push(peripheral_run);
            quote! {}
        }
        SplitConnection::Serial => {
            let peripheral_serial = peripheral_config
                .serial
                .clone()
                .expect("Missing peripheral serial config");
            if peripheral_serial.len() != 1 {
                panic!("Peripheral should have only one serial config");
            }
            let serial_init = expand_serial_init(chip, peripheral_serial);

            let uart_instance = format_ident!(
                "{}",
                peripheral_config
                    .serial
                    .as_ref()
                    .expect("Missing peripheral serial config")
                    .first()
                    .expect("Peripheral should have only one serial config")
                    .instance
                    .to_lowercase()
            );
            let peripheral_run = quote! {
                ::rmk::split::peripheral::run_rmk_split_peripheral(#uart_instance)
            };
            tasks.push(peripheral_run);
            if !processors.is_empty() {
                tasks.push(processor_task);
            }
            serial_init
        }
    };
    tasks.extend(registered_processors);
    if let Some(t) = &watchdog_task {
        tasks.push(t.clone());
    }
    if let Some(t) = &usb_task_future {
        tasks.push(t.clone());
    }
    if let Some(t) = &dfu_task {
        tasks.push(t.clone());
    }

    let run_rmk_peripheral = join_all_tasks(tasks);
    quote! {
        #serial_init
        #run_rmk_peripheral
    }
}

/// Returns (device initializations, device_names, processor_names)
pub(crate) fn expand_peripheral_input_device_config(
    id: usize,
    hardware: &Hardware,
) -> (TokenStream2, Vec<TokenStream2>, Vec<TokenStream2>) {
    let mut initializations = TokenStream2::new();
    let mut devices = Vec::new();
    let mut processors = Vec::new();

    let board = &hardware.board;
    let chip = &hardware.chip;
    let battery = &hardware.peripheral_batteries[id];
    let joystick = match board {
        BoardConfig::Split(split) => split.peripheral[id]
            .input_device
            .clone()
            .unwrap_or_default()
            .joystick
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let (adc_devices, adc_processors) =
        expand_adc_device(joystick, battery.adc.as_ref(), chip.series.clone());
    let (battery_devices, battery_processors) = expand_battery_devices(chip, battery);

    for initializer in adc_devices.into_iter().chain(battery_devices) {
        initializations.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    for initializer in adc_processors.into_iter().chain(battery_processors) {
        initializations.extend(initializer.initializer);
        let processor_name = initializer.var_name;
        processors.push(quote! { #processor_name });
    }

    // generate encoder configuration, processors are ignored
    let num_encoders = hardware.board.get_num_encoder();
    // The num_encoders[0] is always the number of encoders on the central, so the offset is the sum of num_encoders[0..id + 1], where id is the index of the peripheral
    let encoder_id_offset = num_encoders[0..id + 1].iter().sum::<usize>();
    let (encoder_devices, _encoder_processors) = match board {
        BoardConfig::Split(split_config) => expand_encoder_device(
            encoder_id_offset,
            split_config.peripheral[id]
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .encoder
                .unwrap_or(Vec::new()),
            chip,
        ),
        _ => (vec![], vec![]),
    };

    for initializer in encoder_devices {
        initializations.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    // generate PMW3610 configuration
    let (pmw3610_devices, _pmw3610_processors) = match board {
        BoardConfig::Split(split_config) => expand_pmw3610_device(
            split_config.peripheral[id]
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .pmw3610
                .unwrap_or(Vec::new()),
            chip,
        ),
        _ => (vec![], vec![]),
    };

    for initializer in pmw3610_devices {
        initializations.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    // generate PMW33xx configuration
    let (pmw33xx_devices, _pmw33xx_processors) = match board {
        BoardConfig::Split(split_config) => expand_pmw33xx_device(
            split_config.peripheral[id]
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .pmw33xx
                .unwrap_or(Vec::new()),
            chip,
        ),
        _ => (vec![], vec![]),
    };

    for initializer in pmw33xx_devices {
        initializations.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    // generate IQS5xx configuration
    let (iqs5xx_devices, _iqs5xx_processors) = match board {
        BoardConfig::Split(split_config) => expand_iqs5xx_device(
            split_config.peripheral[id]
                .input_device
                .clone()
                .unwrap_or(InputDeviceConfig::default())
                .iqs5xx
                .unwrap_or(Vec::new()),
            chip,
        ),
        _ => (vec![], vec![]),
    };

    for initializer in iqs5xx_devices {
        initializations.extend(initializer.initializer);
        let device_name = initializer.var_name;
        devices.push(quote! { #device_name });
    }

    (initializations, devices, processors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_usb_peripherals_use_distinct_explicit_serials() {
        assert_eq!(
            peripheral_serial_id("", 0, 18),
            peripheral_serial_id("RMK", 0, 18)
        );
        for (marker, vial, max_len) in [("vial:f64c2b3c;", true, 18), ("rynk:", false, 27)] {
            let stem = "P".repeat(max_len - 1);
            let first = format!("{marker}{stem}1");
            let second = format!("{marker}{stem}2");
            let (first, limit) = check_serial(&first, vial, !vial).unwrap();
            let (second, _) = check_serial(&second, vial, !vial).unwrap();
            let peripheral = peripheral_serial_id(first, 0, limit);
            assert_eq!(limit, max_len);
            assert!(peripheral.len() <= limit && peripheral.starts_with("q0-"));
            assert_ne!(peripheral, peripheral_serial_id(first, 1, limit));
            assert_ne!(peripheral, peripheral_serial_id(second, 0, limit));
        }
    }

    #[test]
    fn nrf_serial_peripheral_does_not_initialize_host_ble() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/use_config/nrf52840_ble_split/keyboard.toml");
        let mut hardware = rmk_config::KeyboardTomlConfig::new_from_toml_path(&path)
            .hardware()
            .unwrap();
        hardware.dfu = None;
        let features = Some(vec!["usb_log".into()]);
        let ble =
            expand_bind_interrupt_for_split_peripheral(&hardware, 0, &features, false).to_string();
        assert!(ble.contains("build_sdc"));

        // we test serial peripheral case
        let BoardConfig::Split(split) = &mut hardware.board else {
            panic!("expected split fixture");
        };

        split.connection = SplitConnection::Serial;
        // The central still has BLE enabled; the peripheral must only use its wired link.
        assert!(hardware.communication.ble_enabled());
        for usb_only in [false, true] {
            if usb_only {
                hardware.communication = rmk_config::resolved::hardware::CommunicationConfig::Usb(
                    hardware.communication.get_usb_info().unwrap(),
                );
            }
            let irqs = expand_bind_interrupt_for_split_peripheral(&hardware, 0, &features, false)
                .to_string();
            assert!(irqs.contains("USBD"));
            assert!(irqs.contains("vbus_detect"));
            let init =
                crate::codegen::chip::chip_init::chip_init_default(&hardware, Some(0)).to_string();
            for generated in [&irqs, &init] {
                assert!(!generated.contains("nrf_sdc"));
                assert!(!generated.contains("mpsl"));
            }
        }
    }

    #[test]
    fn stm32_peripheral_binds_usb_interrupt_when_host_enabled() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/use_config/rp2040_split/keyboard.toml");
        let mut hardware = rmk_config::KeyboardTomlConfig::new_from_toml_path(&path)
            .hardware()
            .unwrap();
        hardware.chip = ChipModel {
            series: ChipSeries::Stm32,
            chip: "stm32f303cb".into(),
            board: None,
        };
        hardware.communication = rmk_config::resolved::hardware::CommunicationConfig::Usb(
            rmk_config::resolved::hardware::UsbInfo::new("PA11", "PA12", "USB", "USB_LP_CAN_RX0"),
        );
        hardware.dfu = None;

        let disabled =
            expand_bind_interrupt_for_split_peripheral(&hardware, 0, &None, false).to_string();
        assert!(disabled.is_empty());

        let enabled =
            expand_bind_interrupt_for_split_peripheral(&hardware, 0, &None, true).to_string();
        assert!(enabled.contains("embassy_stm32 :: bind_interrupts"));
        assert!(enabled.contains("USB_LP_CAN_RX0"));
        assert!(enabled.contains("embassy_stm32 :: usb :: InterruptHandler"));
    }

    #[test]
    fn serial_peripheral_runs_battery_processors() {
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/use_config/rp2040_split/keyboard.toml");
        let source = std::fs::read_to_string(example).unwrap();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rmk-serial-battery-{unique}.toml"));
        std::fs::write(
            &path,
            format!(
                r#"{source}
[split.peripheral.battery]
charge_state = {{ pin = "PIN_20", low_active = true }}
charge_led = {{ pin = "PIN_21", low_active = false }}
"#
            ),
        )
        .unwrap();
        let config = rmk_config::KeyboardTomlConfig::new_from_toml_path(&path);
        std::fs::remove_file(path).unwrap();
        let mut hardware = config.hardware().unwrap();
        hardware.dfu = None;
        let generated = expand_split_peripheral(
            0,
            &config.identity().unwrap(),
            &hardware,
            syn::parse_quote!(
                mod keyboard {}
            ),
            &Some(vec!["split".into()]),
            None,
        )
        .to_string();
        assert!(generated.contains("BatteryProcessor :: charging_only"));
        assert!(
            generated.contains("run_all ! (battery_processor , charge_led_processor)"),
            "battery processors were created but never run"
        );
    }
}
