use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use rmk_config::SplitConnection;
use rmk_config::resolved::hardware::{BoardConfig, CommunicationConfig};
use rmk_config::resolved::{Behavior, Hardware, Host};
use syn::ItemMod;

use super::override_helper::Overwritten;
use crate::codegen::chip::flash::expand_dfu_interface;
use crate::codegen::feature::{get_rmk_features, is_feature_enabled};

#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_rmk_entry(
    hardware: &Hardware,
    host: &Host,
    behavior: &Behavior,
    item_mod: &ItemMod,
    devices: Vec<TokenStream2>,
    processors: Vec<TokenStream2>,
    registered_processors: Vec<TokenStream2>,
    watchdog_task: Option<TokenStream2>,
) -> TokenStream2 {
    // If there is a function with `#[Overwritten(entry)]`, override the entry
    let entry_override = item_mod.content.as_ref().and_then(|(_, items)| {
        items.iter().find_map(|item| {
            if let syn::Item::Fn(item_fn) = item
                && let Some(Ok(Overwritten::Entry)) =
                    super::override_helper::find_overwritten(item_fn)
            {
                let content = &item_fn.block.stmts;
                return Some(quote! { #(#content)* });
            }
            None
        })
    });
    entry_override.unwrap_or(rmk_entry_select(
        hardware,
        host,
        behavior,
        devices,
        processors,
        registered_processors,
        watchdog_task,
    ))
}

pub(crate) fn rmk_entry_select(
    hardware: &Hardware,
    host: &Host,
    behavior: &Behavior,
    devices: Vec<TokenStream2>,
    processors: Vec<TokenStream2>,
    registered_processors: Vec<TokenStream2>,
    watchdog_task: Option<TokenStream2>,
) -> TokenStream2 {
    let auto_mouse_layer_enabled = !behavior.auto_mouse_layer.is_empty();
    let auto_mouse_layer_prelude = auto_mouse_layer_enabled.then(|| {
        quote! {
            let mut auto_mouse_layer = ::rmk::processor::builtin::auto_mouse_layer::AutoMouseLayerProcessor::new(&keymap);
        }
    });
    let devices_task = {
        let mut devs = devices.clone();
        devs.push(quote! {matrix});
        if hardware.storage.is_some() {
            devs.push(quote! {storage});
        }
        quote! {
            ::rmk::run_all! (
                #(#devs),*
            )
        }
    };
    let mut processors = processors;
    if auto_mouse_layer_enabled {
        processors.push(quote! {auto_mouse_layer});
    }
    let processors_task = (!processors.is_empty()).then(|| {
        quote! {
            ::rmk::run_all! (
                #(#processors),*
            )
        }
    });

    let board = &hardware.board;
    // A BLE split central's transport takes one matrix region per peripheral.
    let split_peripheral_matrices = match board {
        BoardConfig::Split(split) if matches!(split.connection, SplitConnection::Ble) => {
            let peripheral_matrices = split.peripheral.iter().map(|p| {
                let rows = p.rows as u8;
                let cols = p.cols as u8;
                let row_offset = p.row_offset as u8;
                let col_offset = p.col_offset as u8;
                quote! {
                    ::rmk::split::PeripheralMatrixConfig {
                        rows: #rows,
                        cols: #cols,
                        row_offset: #row_offset,
                        col_offset: #col_offset,
                    }
                }
            });
            quote! { , [#(#peripheral_matrices),*] }
        }
        _ => quote! {},
    };
    let (transport_prelude, transport_tasks) =
        transport_setup(host, hardware, split_peripheral_matrices);

    let entry = match board {
        BoardConfig::Split(split_config) => {
            let keyboard_task = quote! {
                keyboard.run(),
            };
            let mut tasks = vec![devices_task, keyboard_task];
            tasks.extend(registered_processors);
            tasks.extend(transport_tasks);
            tasks.extend(watchdog_task);
            tasks.extend(processors_task);
            match split_config.connection {
                SplitConnection::Ble => {}
                SplitConnection::Serial => {
                    let central_serials = split_config
                        .central
                        .serial
                        .as_deref()
                        .expect("No serial defined for central");
                    split_config
                        .peripheral
                        .iter()
                        .enumerate()
                        .for_each(|(idx, p)| {
                            let row = p.rows as u8;
                            let col = p.cols as u8;
                            let row_offset = p.row_offset as u8;
                            let col_offset = p.col_offset as u8;
                            let uart_instance =
                                format_ident!(
                            "{}",
                            central_serials
                                .get(idx)
                                .expect("No or not enough serial defined for peripheral in central")
                                .instance
                                .to_lowercase()
                        );
                            let rmk_features = get_rmk_features();
                            let dfu_split_enabled = is_feature_enabled(&rmk_features, "dfu_split");
                            let policy = if dfu_split_enabled {
                                match p.update_policy {
                                    Some(rmk_config::UpdatePolicy::Force) => {
                                        quote! { ::rmk::split::central::UpdatePolicy::Force }
                                    }
                                    _ => quote! { ::rmk::split::central::UpdatePolicy::MatchHash },
                                }
                            } else {
                                quote! {}
                            };
                            tasks.push(quote! {
                                ::rmk::split::central::run_peripheral_manager(
                                    #idx,
                                    #uart_instance,
                                    ::rmk::split::PeripheralMatrixConfig {
                                        rows: #row,
                                        cols: #col,
                                        row_offset: #row_offset,
                                        col_offset: #col_offset,
                                    },
                                    #policy
                                )
                            });
                        });
                }
            }
            let joined = join_all_tasks(tasks);
            quote! {
                #transport_prelude
                #auto_mouse_layer_prelude
                #joined
            }
        }
        BoardConfig::UniBody(_) => rmk_entry_unibody(
            transport_prelude,
            auto_mouse_layer_prelude,
            transport_tasks,
            devices_task,
            processors_task,
            registered_processors,
            watchdog_task,
        ),
    };

    quote! {
        use ::rmk::core_traits::Runnable;
        #entry
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rmk_entry_unibody(
    transport_prelude: TokenStream2,
    auto_mouse_layer_prelude: Option<TokenStream2>,
    transport_tasks: Vec<TokenStream2>,
    devices_task: TokenStream2,
    processors_task: Option<TokenStream2>,
    registered_processors: Vec<TokenStream2>,
    watchdog_task: Option<TokenStream2>,
) -> TokenStream2 {
    let keyboard_task = quote! {
        keyboard.run()
    };

    let mut tasks = vec![devices_task, keyboard_task];
    tasks.extend(processors_task);
    tasks.extend(registered_processors);
    tasks.extend(transport_tasks);
    tasks.extend(watchdog_task);
    let joined = join_all_tasks(tasks);
    quote! {
        #transport_prelude
        #auto_mouse_layer_prelude
        #joined
    }
}

/// Build (`let transport = ...;` prelude, transport run tasks) for the active
/// communication config.
fn transport_setup(
    host: &Host,
    hardware: &Hardware,
    split_peripheral_matrices: TokenStream2,
) -> (TokenStream2, Vec<TokenStream2>) {
    let communication = &hardware.communication;
    let dfu_interface = expand_dfu_interface(hardware.dfu.as_ref());
    let wpm_prelude = quote! {
        let mut wpm_processor = ::rmk::processor::builtin::wpm::WpmProcessor::new();
    };
    let wpm_task = quote! { wpm_processor.run() };

    let with_host = (host.vial_enabled || host.rynk_enabled)
        .then(|| quote! { .with_host_service(&host_service) });

    let usb_device_config = if matches!(communication, CommunicationConfig::Both(_, _)) {
        quote! { rmk_config.device_config.clone() }
    } else {
        quote! { rmk_config.device_config }
    };
    let dfu_split_arg = cfg!(feature = "dfu_split").then(|| {
        let count = match &hardware.board {
            BoardConfig::Split(split) => split.peripheral.len(),
            BoardConfig::UniBody(_) => 0,
        };
        quote! { , #count }
    });
    let usb_prelude = quote! {
        let mut usb_transport = ::rmk::usb::UsbTransport::new(driver, #usb_device_config #dfu_split_arg)#with_host;
    };
    let ble_prelude = quote! {
        let mut ble_transport = ::rmk::ble::BleTransport::new(ble_controller, ble_addr, rmk_config #split_peripheral_matrices) #with_host;
    };
    let ble_task = quote! { ble_transport.run() };

    let (transport, mut tasks) = match communication {
        CommunicationConfig::Usb(_) => (usb_prelude, vec![quote! { usb_transport.run() }]),
        CommunicationConfig::Ble(_) => (ble_prelude, vec![ble_task]),
        CommunicationConfig::Both(_, _) => (
            quote! { #usb_prelude #ble_prelude },
            vec![quote! { usb_transport.run() }, ble_task],
        ),
        CommunicationConfig::None => panic!("USB and BLE are both disabled"),
    };
    if !dfu_interface.is_empty() {
        tasks.push(quote! { dfu_iface.run() });
    }
    tasks.push(wpm_task);
    (quote! { #wpm_prelude #dfu_interface #transport }, tasks)
}

pub(crate) fn expand_tasks(tasks: Vec<TokenStream2>) -> TokenStream2 {
    tasks
        .into_iter()
        .reduce(|joined, task| {
            quote! {
                ::rmk::embassy_futures::join::join(#joined, #task)
            }
        })
        .unwrap_or_default()
}

pub(crate) fn join_all_tasks(tasks: Vec<TokenStream2>) -> TokenStream2 {
    let joined = expand_tasks(tasks);
    quote! {
        #joined.await;
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rmk_config::KeyboardTomlConfig;

    use super::*;

    #[test]
    fn keyboard_owns_sleep_management_for_each_transport() {
        for example in [
            "rp2040",
            "esp32c3_ble",
            "nrf52840_ble",
            "rp2040_split",
            "nrf52840_ble_split",
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../examples/use_config/{example}/keyboard.toml"));
            let config = KeyboardTomlConfig::new_from_toml_path(&path);
            let entry = rmk_entry_select(
                &config.hardware().unwrap(),
                &config.host(),
                &config.behavior().unwrap(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            );
            assert_eq!(
                entry.to_string().matches("run_sleep_manager").count(),
                0,
                "{example}"
            );
        }
    }
}
