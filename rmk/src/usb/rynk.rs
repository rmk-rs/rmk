//! Rynk over a vendor-specific USB bulk interface.

#[cfg(not(any(feature = "esp32s3", feature = "esp32s31")))]
use embassy_usb::EndpointOptions;
use embassy_usb::driver::{Driver, Endpoint, EndpointIn, EndpointOut};
use embassy_usb::{Builder, msos};
use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use rmk_types::protocol::rynk::{RYNK_USB_INTERFACE_CLASS, RYNK_USB_INTERFACE_PROTOCOL, RYNK_USB_INTERFACE_SUBCLASS};

use super::HostSession;

#[cfg(feature = "rynk")]
impl<const HAS_KEYMAP: bool> HostSession for crate::host::rynk::RynkService<'_, HAS_KEYMAP> {
    async fn serve<R: Read, W: Write>(&self, rx: &mut R, tx: &mut W) {
        self.run(rx, tx).await
    }
}

#[cfg(feature = "dongle")]
impl HostSession for crate::dongle::DongleRouter {
    const IS_DONGLE: bool = true;
    async fn serve<R: Read, W: Write>(&self, rx: &mut R, tx: &mut W) {
        self.run_session(rx, tx).await
    }
}

#[cfg(feature = "_usb_high_speed")]
const RYNK_USB_MAX_PACKET_SIZE: usize = 512;
#[cfg(not(feature = "_usb_high_speed"))]
const RYNK_USB_MAX_PACKET_SIZE: usize = 64;

/// GUID WinUSB registers the Rynk interface under; Windows hosts open the
/// device node by it.
const DEVICE_INTERFACE_GUID: &str = "{CE60F742-A8DB-43C4-8B97-7C41B43CD4AA}";

pub(crate) struct HostUsbReader<D: Driver<'static>> {
    ep: D::EndpointOut,
    buf: [u8; RYNK_USB_MAX_PACKET_SIZE],
    pos: usize,
    len: usize,
}

/// Writer half of the Rynk USB transport.
pub(crate) struct HostUsbWriter<D: Driver<'static>> {
    ep: D::EndpointIn,
}

/// Build the Rynk vendor bulk interface and its WinUSB binding.
pub(crate) fn build_host_usb<D: Driver<'static>>(
    builder: &mut Builder<'static, D>,
    composite: bool,
) -> (HostUsbReader<D>, HostUsbWriter<D>) {
    builder.msos_descriptor(msos::windows_version::WIN8_1, super::MSOS_VENDOR_CODE);
    let compatible_id = || msos::CompatibleIdFeatureDescriptor::new("WINUSB", "");
    let interface_guid = || {
        msos::RegistryPropertyFeatureDescriptor::new(
            "DeviceInterfaceGUIDs",
            msos::PropertyData::RegMultiSz(&[DEVICE_INTERFACE_GUID]),
        )
    };

    // Windows binds the whole device when the host interface is the only function.
    if !composite {
        builder.msos_feature(compatible_id());
        builder.msos_feature(interface_guid());
    }
    let mut function = builder.function(
        RYNK_USB_INTERFACE_CLASS,
        RYNK_USB_INTERFACE_SUBCLASS,
        RYNK_USB_INTERFACE_PROTOCOL,
    );
    if composite {
        function.msos_feature(compatible_id());
        function.msos_feature(interface_guid());
    }
    let mut interface = function.interface();
    let mut alt = interface.alt_setting(
        RYNK_USB_INTERFACE_CLASS,
        RYNK_USB_INTERFACE_SUBCLASS,
        RYNK_USB_INTERFACE_PROTOCOL,
        None,
    );
    #[cfg(not(any(feature = "esp32s3", feature = "esp32s31")))]
    let options = EndpointOptions::new();
    #[cfg(any(feature = "esp32s3", feature = "esp32s31"))]
    let options = RYNK_USB_MAX_PACKET_SIZE as u16;
    let ep_out = alt.endpoint_bulk_out(None, options);
    let ep_in = alt.endpoint_bulk_in(None, options);
    (
        HostUsbReader {
            ep: ep_out,
            buf: [0; RYNK_USB_MAX_PACKET_SIZE],
            pos: 0,
            len: 0,
        },
        HostUsbWriter { ep: ep_in },
    )
}

/// Rynk session loop
pub(crate) async fn run_host_usb<D: Driver<'static>, S: HostSession>(
    receiver: &mut HostUsbReader<D>,
    sender: &mut HostUsbWriter<D>,
    service: &S,
) -> ! {
    loop {
        receiver.ep.wait_enabled().await;
        // A bus reset voids any half-consumed packet from the last session.
        receiver.pos = 0;
        receiver.len = 0;
        service.serve(receiver, sender).await;
    }
}

impl<D: Driver<'static>> ErrorType for HostUsbReader<D> {
    type Error = ErrorKind;
}

impl<D: Driver<'static>> Read for HostUsbReader<D> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pos < self.len {
                let n = (self.len - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            // Zero-length packets are transfer delimiters, not data — and not
            // EOF, which is what returning `Ok(0)` would mean. Read on.
            let packet_size = usize::from(self.ep.info().max_packet_size);
            let direct = buf.len() >= packet_size;
            let packet = if direct {
                &mut buf[..packet_size]
            } else {
                self.pos = 0;
                &mut self.buf[..packet_size]
            };
            let len = self.ep.read_transfer(packet).await.map_err(|_| ErrorKind::Other)?;
            if !direct {
                self.len = len;
            } else if len != 0 {
                return Ok(len);
            }
        }
    }
}

impl<D: Driver<'static>> ErrorType for HostUsbWriter<D> {
    type Error = ErrorKind;
}

/// A bulk-IN transfer completes on the host only at a short packet, so a write
/// that's a multiple of the max packet size is terminated with a zero-length
/// packet — otherwise the host read hangs (hit at Full-Speed's 64 bytes).
impl<D: Driver<'static>> Write for HostUsbWriter<D> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if !buf.is_empty() {
            self.ep.write_transfer(buf, true).await.map_err(|_| ErrorKind::Other)?;
        }
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        // `write` hands packets straight to the endpoint; nothing is buffered.
        Ok(())
    }
}
