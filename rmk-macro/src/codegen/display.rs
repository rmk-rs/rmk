use std::collections::BTreeMap;

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use rmk_config::resolved::hardware::{
    ChipSeries, CommunicationProtocol, DisplayConfig, DisplayDriver, I2cConfig,
};

/// Generate display initialization, interrupt bindings, and the processor task.
pub(crate) fn expand_display_config(
    chip_series: &ChipSeries,
    config: Option<&DisplayConfig>,
) -> (TokenStream, TokenStream, Option<TokenStream>) {
    let Some(config) = config else {
        return (TokenStream::new(), TokenStream::new(), None);
    };
    let CommunicationProtocol::I2c(i2c) = &config.protocol else {
        panic!("SPI display interface is not yet supported");
    };
    let (i2c_init, interrupts) = expand_i2c(chip_series, i2c);
    let driver_init = expand_display_driver_init(config, i2c.address);
    let processor_init = expand_display_processor_init(config);
    let init = quote! {
        #i2c_init
        #driver_init
        #processor_init
    };

    (init, interrupts, Some(quote! { display_processor.run() }))
}

fn expand_i2c(chip_series: &ChipSeries, i2c: &I2cConfig) -> (TokenStream, TokenStream) {
    let instance = format_ident!("{}", i2c.instance.to_uppercase());
    let interrupt_instance = format_ident!("{}", i2c.instance);
    let sda = format_ident!("{}", i2c.sda);
    let scl = format_ident!("{}", i2c.scl);

    match chip_series {
        ChipSeries::Rp2040 => {
            let irq = format_ident!("{}_IRQ", i2c.instance);
            let init = quote! {
                let display_i2c = ::embassy_rp::i2c::I2c::new(
                    p.#instance, p.#scl, p.#sda, Irqs, ::embassy_rp::i2c::Config::default()
                );
            };
            let interrupts = quote! {
                #irq => ::embassy_rp::i2c::InterruptHandler<::embassy_rp::peripherals::#interrupt_instance>;
            };
            (init, interrupts)
        }
        ChipSeries::Nrf52 => {
            let init = quote! {
                static DISPLAY_I2C_BUF: ::static_cell::StaticCell<[u8; 256]> = ::static_cell::StaticCell::new();
                let display_i2c_buf = DISPLAY_I2C_BUF.init([0u8; 256]);
                let display_i2c = ::embassy_nrf::twim::Twim::new(
                    p.#instance, Irqs, p.#sda, p.#scl, ::embassy_nrf::twim::Config::default(), display_i2c_buf
                );
            };
            let interrupts = quote! {
                #interrupt_instance => ::embassy_nrf::twim::InterruptHandler<::embassy_nrf::peripherals::#interrupt_instance>;
            };
            (init, interrupts)
        }
        ChipSeries::Stm32 => {
            let (Some(tx_dma), Some(rx_dma), Some(tx_dma_irq), Some(rx_dma_irq)) =
                (&i2c.tx_dma, &i2c.rx_dma, &i2c.tx_dma_irq, &i2c.rx_dma_irq)
            else {
                panic!(
                    "STM32 I2C displays require `tx_dma`, `rx_dma`, `tx_dma_irq`, and `rx_dma_irq` in the display's `protocol.i2c` table"
                );
            };
            let tx_dma = format_ident!("{}", tx_dma);
            let rx_dma = format_ident!("{}", rx_dma);
            let event_irq = i2c
                .event_irq
                .clone()
                .unwrap_or_else(|| format!("{instance}_EV"));
            let error_irq = i2c
                .error_irq
                .clone()
                .unwrap_or_else(|| format!("{instance}_ER"));

            let init = quote! {
                let display_i2c = ::embassy_stm32::i2c::I2c::new(
                    p.#instance, p.#scl, p.#sda, p.#tx_dma, p.#rx_dma, Irqs,
                    ::embassy_stm32::i2c::Config::default(),
                );
            };

            // A vector can serve multiple DMA channels or both I2C handlers.
            let mut bindings = BTreeMap::<_, Vec<_>>::new();
            for (irq, handler) in [
                (
                    &event_irq,
                    quote! { ::embassy_stm32::i2c::EventInterruptHandler<::embassy_stm32::peripherals::#instance> },
                ),
                (
                    &error_irq,
                    quote! { ::embassy_stm32::i2c::ErrorInterruptHandler<::embassy_stm32::peripherals::#instance> },
                ),
                (
                    tx_dma_irq,
                    quote! { ::embassy_stm32::dma::InterruptHandler<::embassy_stm32::peripherals::#tx_dma> },
                ),
                (
                    rx_dma_irq,
                    quote! { ::embassy_stm32::dma::InterruptHandler<::embassy_stm32::peripherals::#rx_dma> },
                ),
            ] {
                bindings.entry(irq).or_default().push(handler);
            }
            let interrupts = bindings
                .into_iter()
                .map(|(irq, handlers)| {
                    let irq = format_ident!("{}", irq);
                    quote! { #irq => #(#handlers),*; }
                })
                .collect();
            (init, interrupts)
        }
        ChipSeries::Esp32 => {
            // The display drivers need `embedded_hal_async::i2c::I2c`, which esp-hal implements for
            // the async driver only.
            let init = quote! {
                let display_i2c = ::esp_hal::i2c::master::I2c::new(
                    p.#instance, ::esp_hal::i2c::master::Config::default()
                )
                .unwrap()
                .with_sda(p.#sda)
                .with_scl(p.#scl)
                .into_async();
            };
            (init, TokenStream::new())
        }
    }
}

fn expand_display_driver_init(config: &DisplayConfig, address: u8) -> TokenStream {
    let rotation = match config.rotation {
        0 => quote! { Rotate0 },
        90 => quote! { Rotate90 },
        180 => quote! { Rotate180 },
        270 => quote! { Rotate270 },
        rotation => panic!(
            "Unsupported display rotation '{}'. Supported: 0, 90, 180, 270",
            rotation
        ),
    };

    match &config.driver {
        DisplayDriver::Ssd1306 => {
            let display_size = parse_ssd1306_size(&config.size);
            quote! {
                let display_interface = ::rmk::display::ssd1306::I2CDisplayInterface::new_custom_address(display_i2c, #address);
                let display = ::rmk::display::ssd1306::Ssd1306Async::new(
                    display_interface,
                    #display_size,
                    ::rmk::display::ssd1306::prelude::DisplayRotation::#rotation,
                ).into_buffered_graphics_mode();
            }
        }
        driver @ (DisplayDriver::Sh1106
        | DisplayDriver::Sh1107
        | DisplayDriver::Sh1108
        | DisplayDriver::Ssd1309) => {
            let display_variant_path = parse_oled_async_variant(driver, &config.size);
            quote! {
                let display_interface = ::rmk::display::display_interface_i2c::I2CInterface::new(display_i2c, #address, 0x40);
                let display: ::rmk::display::oled_async::mode::graphics::GraphicsMode<_, _> =
                    ::rmk::display::oled_async::Builder::new(#display_variant_path {})
                        .with_rotation(::rmk::display::oled_async::displayrotation::DisplayRotation::#rotation)
                        .connect(display_interface)
                        .into();
            }
        }
    }
}

fn expand_display_processor_init(config: &DisplayConfig) -> TokenStream {
    let constructor = if let Some(renderer_path) = &config.renderer {
        // Allow bare names like "OledRenderer" as shorthand for "::rmk::display::OledRenderer".
        let full_path = if renderer_path.contains("::") {
            renderer_path.clone()
        } else {
            format!("::rmk::display::{}", renderer_path)
        };
        let renderer_type: syn::Type = syn::parse_str(&full_path)
            .unwrap_or_else(|e| panic!("Invalid renderer type path '{}': {}", renderer_path, e));
        quote! {
            ::rmk::display::DisplayProcessor::with_renderer(
                display,
                #renderer_type::default(),
            )
        }
    } else {
        quote! {
            ::rmk::display::DisplayProcessor::new(display)
        }
    };

    let render_interval = config.render_interval.map(|ms| {
        quote! {
            .with_render_interval(::embassy_time::Duration::from_millis(#ms))
        }
    });

    let min_render_interval = config.min_render_interval.map(|ms| {
        quote! {
            .with_min_render_interval(::embassy_time::Duration::from_millis(#ms))
        }
    });

    quote! {
        let mut display_processor = #constructor
            #render_interval
            #min_render_interval;
    }
}

fn parse_ssd1306_size(size: &str) -> TokenStream {
    match size {
        "128x64" => quote! { ::rmk::display::ssd1306::prelude::DisplaySize128x64 },
        "128x32" => quote! { ::rmk::display::ssd1306::prelude::DisplaySize128x32 },
        "96x16" => quote! { ::rmk::display::ssd1306::prelude::DisplaySize96x16 },
        "72x40" => quote! { ::rmk::display::ssd1306::prelude::DisplaySize72x40 },
        "64x48" => quote! { ::rmk::display::ssd1306::prelude::DisplaySize64x48 },
        _ => panic!(
            "Unsupported SSD1306 display size '{}'. Supported: 128x64, 128x32, 96x16, 72x40, 64x48",
            size
        ),
    }
}

fn parse_oled_async_variant(driver: &DisplayDriver, size: &str) -> TokenStream {
    let (module, variant_name) = match (driver, size) {
        (DisplayDriver::Sh1106, "128x64") => ("sh1106", "Sh1106_128_64"),
        (DisplayDriver::Sh1107, "64x128") => ("sh1107", "Sh1107_64_128"),
        (DisplayDriver::Sh1107, "128x128") => ("sh1107", "Sh1107_128_128"),
        (DisplayDriver::Sh1108, "64x160") => ("sh1108", "Sh1108_64_160"),
        (DisplayDriver::Sh1108, "96x160") => ("sh1108", "Sh1108_96_160"),
        (DisplayDriver::Sh1108, "128x160") => ("sh1108", "Sh1108_128_160"),
        (DisplayDriver::Sh1108, "160x160") => ("sh1108", "Sh1108_160_160"),
        (DisplayDriver::Ssd1309, "128x64") => ("ssd1309", "Ssd1309_128_64"),
        (DisplayDriver::Sh1106, _) => {
            panic!(
                "Unsupported SH1106 display size '{}'. Supported: 128x64",
                size
            )
        }
        (DisplayDriver::Sh1107, _) => {
            panic!(
                "Unsupported SH1107 display size '{}'. Supported: 64x128, 128x128",
                size
            )
        }
        (DisplayDriver::Sh1108, _) => panic!(
            "Unsupported SH1108 display size '{}'. Supported: 64x160, 96x160, 128x160, 160x160",
            size
        ),
        (DisplayDriver::Ssd1309, _) => {
            panic!(
                "Unsupported SSD1309 display size '{}'. Supported: 128x64",
                size
            )
        }
        _ => unreachable!(),
    };

    let module_ident = format_ident!("{}", module);
    let variant_ident = format_ident!("{}", variant_name);

    quote! { ::rmk::display::oled_async::displays::#module_ident::#variant_ident }
}
