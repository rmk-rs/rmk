use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_usb::Handler;
use embassy_usb::class::dfu::device::consts::{DfuAttributes, Status};
use embassy_usb::class::dfu::device::dfu_mode::{self, DfuState};
use embassy_usb::control::{InResponse, OutResponse, Recipient, Request, RequestType};
use embassy_usb::types::{InterfaceNumber, StringIndex};
use static_cell::StaticCell;

use crate::dfu::session::Session;
use crate::event::{BLOCK_SIZE_DFU, DfuCmd, DfuTarget, MAX_DFU_ALTS};

// Embassy owns the proxy inside DfuState. GETSTATUS needs the same session
// to wait for the actual flash or peripheral acknowledgement.
static USB_SESSION: Mutex<crate::RawMutex, RefCell<Option<Session>>> = Mutex::new(RefCell::new(None));

struct ProxyUsbDfuHandler {
    target: DfuTarget,
    written: u32,
}

impl dfu_mode::Handler for ProxyUsbDfuHandler {
    fn start(&mut self) -> Result<(), Status> {
        self.written = 0;
        USB_SESSION.lock(|slot| {
            slot.take();
            let session = Session::claim().map_err(|_| Status::ErrNotDone)?;
            crate::dfu::dfu_lock_check().map_err(|_| Status::ErrVendor)?;
            session.start(self.target);
            slot.replace(Some(session));
            Ok(())
        })
    }

    fn write(&mut self, data: &[u8]) -> Result<(), Status> {
        let buf = heapless::Vec::from_slice(data).map_err(|_| Status::ErrAddress)?;
        let offset = self.written;
        self.written = offset.checked_add(data.len() as u32).ok_or(Status::ErrAddress)?;
        USB_SESSION.lock(|slot| {
            slot.borrow()
                .as_ref()
                .ok_or(Status::ErrNotDone)?
                .submit(DfuCmd::Write(self.target, offset, buf))
                .map_err(|_| Status::ErrWrite)
        })
    }

    fn finish(&mut self) -> Result<(), Status> {
        USB_SESSION.lock(|slot| {
            slot.borrow()
                .as_ref()
                .ok_or(Status::ErrNotDone)?
                .submit(DfuCmd::Finish(self.target, None))
                .map_err(|_| Status::ErrWrite)
        })
    }

    // Only the target resets, after mark_updated succeeds.
    fn system_reset(&mut self) {}
}

/// Owner of every DFU alternate setting registered on a single USB interface.
///
/// Alt 0 is the device's own DFU download (forwarded by [`ProxyUsbDfuHandler`]
/// with `DfuTarget::Central` to the async updater); alt 1..N are split
/// peripheral slots (requires `dfu_split`), forwarded with
/// `DfuTarget::ForwardPeripheral(n)`. Routes by the current alternate setting and
/// injects adaptive host-side flow control (`dfuDNBUSY`) while commands are
/// still in flight.
struct UsbDfuIface {
    handlers: [Option<DfuState<ProxyUsbDfuHandler>>; MAX_DFU_ALTS],
    current_alt: u8,
    /// A submitted block, with true marking the final zero-length download.
    pending: Option<bool>,
}

impl Handler for UsbDfuIface {
    fn set_alternate_setting(&mut self, _iface: InterfaceNumber, alternate_setting: u8) {
        if (alternate_setting as usize) < self.handlers.len() {
            self.current_alt = alternate_setting;
        }
    }

    fn control_out(&mut self, req: Request, data: &[u8]) -> Option<OutResponse> {
        const DFU_DNLOAD: u8 = 1;
        const DFU_CLRSTATUS: u8 = 4;
        const DFU_ABORT: u8 = 6;
        if req.request_type != RequestType::Class || req.recipient != Recipient::Interface {
            return None;
        }
        if matches!(req.request, DFU_CLRSTATUS | DFU_ABORT) {
            self.reset();
        }
        let handler = self.handlers[self.current_alt as usize].as_mut()?;
        if req.request != DFU_DNLOAD {
            return handler.control_out(req, data);
        }
        if self.pending.is_some() {
            return Some(OutResponse::Rejected);
        }
        // Block zero restarts a download interrupted before the previous ABORT.
        if req.value == 0 && !data.is_empty() {
            handler.control_out(
                Request {
                    request: DFU_CLRSTATUS,
                    length: 0,
                    ..req
                },
                &[],
            );
        }
        let reply = handler.control_out(req, data);
        if matches!(reply, Some(OutResponse::Accepted)) && USB_SESSION.lock(|s| s.borrow().is_some()) {
            self.pending = Some(data.is_empty());
        }
        reply
    }

    fn reset(&mut self) {
        self.pending = None;
        USB_SESSION.lock(|slot| slot.take());
    }

    fn control_in<'a>(&'a mut self, req: Request, buf: &'a mut [u8]) -> Option<InResponse<'a>> {
        const DFU_GETSTATUS: u8 = 3;
        let handler = self.handlers[self.current_alt as usize].as_mut()?;
        if let Some(finishing) = self.pending
            && req.request == DFU_GETSTATUS
            && req.request_type == RequestType::Class
            && req.recipient == Recipient::Interface
        {
            match USB_SESSION.lock(|slot| slot.borrow().as_ref().and_then(Session::poll)) {
                None => {
                    // After the zero-length block hosts poll dfuMANIFEST, not dfuDNBUSY.
                    let state = if finishing { 7 } else { 4 };
                    buf[..6].copy_from_slice(&[0, 10, 0, 0, state, 0]);
                    return Some(InResponse::Accepted(&buf[..6]));
                }
                Some(result) => {
                    self.pending = None;
                    if result.is_err() {
                        handler.set_to_firmware_error();
                    }
                    if finishing || result.is_err() {
                        USB_SESSION.lock(|slot| slot.take());
                    }
                }
            }
        }
        handler.control_in(req, buf)
    }
}

/// Provides the DFU product string for the DFU interface's alt settings.
///
/// DFU hosts (e.g. dfu-util) show this string in place of the raw index; it is
/// parked alongside [`UsbDfuIface`] so it lives for the USB device's lifetime.
struct DfuStringProvider {
    string_idx: StringIndex,
    string_val: &'static str,
}

impl Handler for DfuStringProvider {
    fn get_string(&mut self, index: StringIndex, _lang_id: u16) -> Option<&'static str> {
        (index == self.string_idx).then_some(self.string_val)
    }
}

/// Register a DFU interface on the USB builder.
///
/// Alt 0 is the device's own DFU download partition; `num_peripherals` more
/// alts (up to `MAX_DFU_ALTS` total) become split
/// peripheral slots (requires `dfu_split`). The parked proxy ([`UsbDfuIface`])
/// does all routing and never touches flash — downloads flow through the
/// command channel to the [`FlashDfuHandler`](crate::dfu::FlashDfuHandler)
/// updater task.
pub(crate) fn register_dfu_iface<D: embassy_usb::driver::Driver<'static>>(
    builder: &mut embassy_usb::Builder<'static, D>,
    product_name: &'static str,
    #[cfg(feature = "dfu_split")] num_peripherals: usize,
) {
    // Both targets can answer GETSTATUS after committing. Returning to
    // dfuIDLE avoids a second bus reset when dfu-util is invoked with -R.
    let string_idx = builder.string();
    #[cfg(not(feature = "dfu_split"))]
    let num_peripherals: usize = 0;
    let mut handlers: [Option<DfuState<ProxyUsbDfuHandler>>; MAX_DFU_ALTS] = Default::default();
    {
        let mut func = builder.function(0, 0, 0);
        let mut iface = func.interface();
        let [lo, hi] = (BLOCK_SIZE_DFU as u16).to_le_bytes();
        for (alt, handler) in handlers.iter_mut().enumerate().take(num_peripherals.saturating_add(1)) {
            let target = match alt {
                0 => DfuTarget::Central,
                n => DfuTarget::ForwardPeripheral((n - 1) as u8),
            };
            let attrs = DfuAttributes::CAN_DOWNLOAD | DfuAttributes::MANIFESTATION_TOLERANT;
            // DFU mode, 2500 ms detach timeout, DFU 1.1.
            iface
                .alt_setting(0xfe, 1, 2, Some(string_idx))
                .descriptor(0x21, &[attrs.bits(), 0xc4, 0x09, lo, hi, 0x10, 0x01]);
            *handler = Some(DfuState::new(ProxyUsbDfuHandler { target, written: 0 }, attrs));
        }
    }

    static DFU_IFACE: StaticCell<UsbDfuIface> = StaticCell::new();
    let dfu_iface = DFU_IFACE.init(UsbDfuIface {
        handlers,
        current_alt: 0,
        pending: None,
    });
    builder.handler(dfu_iface);

    static STRING_PROVIDER: StaticCell<DfuStringProvider> = StaticCell::new();
    let string_provider = STRING_PROVIDER.init(DfuStringProvider {
        string_idx,
        string_val: product_name,
    });
    builder.handler(string_provider);
}

#[cfg(all(test, feature = "storage", not(feature = "dfu_lock")))]
mod tests {
    use embassy_futures::select::select;
    use embassy_usb::driver::Direction;

    use super::*;
    use crate::core_traits::Runnable;
    use crate::dfu::{FlashDfuHandler, FlashMutex, Partition};
    use crate::test_support::{InMemoryFlash, test_block_on};

    #[test]
    fn usb_dfu_reports_busy_until_flash_completes_and_rejects_failed_writes() {
        test_block_on(async {
            let flash = InMemoryFlash::<8192, 4096, 4>::new();
            let mutex = FlashMutex::new(crate::storage::async_flash_wrapper(flash.clone()));
            let mut handler = FlashDfuHandler::new(Partition::new(&mutex, 0, 4096), Partition::new(&mutex, 4096, 4096));
            let mut usb = UsbDfuIface {
                handlers: Default::default(),
                current_alt: 0,
                pending: None,
            };
            usb.handlers[0] = Some(DfuState::new(
                ProxyUsbDfuHandler {
                    target: DfuTarget::Central,
                    written: 0,
                },
                DfuAttributes::CAN_DOWNLOAD,
            ));
            let write = Request {
                direction: Direction::Out,
                request_type: RequestType::Class,
                recipient: Recipient::Interface,
                request: 1,
                value: 0,
                index: 0,
                length: 8,
            };
            let status = Request {
                direction: Direction::In,
                request: 3,
                length: 6,
                ..write
            };
            let mut buf = [0; 6];
            select(handler.run(), async {
                assert_eq!(usb.control_out(write, &[1; 8]), Some(OutResponse::Accepted));
                assert!(Session::claim().is_err());
                assert_eq!(
                    usb.control_in(status, &mut buf),
                    Some(InResponse::Accepted(&[0, 10, 0, 0, 4, 0]))
                );
                embassy_time::Timer::after_millis(1).await;
                usb.control_in(status, &mut buf);
                assert_eq!((buf[0], buf[4]), (0, 5));
                flash.fail_writes(true);
                assert_eq!(
                    usb.control_out(Request { value: 1, ..write }, &[2; 8]),
                    Some(OutResponse::Accepted)
                );
                embassy_time::Timer::after_millis(1).await;
                usb.control_in(status, &mut buf);
                assert_ne!(buf[0], 0);
                assert!(Session::claim().is_ok());
            })
            .await;
        });
    }
}
