//! Rynk over a vendor-specific USB bulk interface.

#[cfg(not(any(feature = "esp32s3", feature = "esp32s31")))]
use embassy_usb::EndpointOptions;
use embassy_usb::driver::{Driver, Endpoint, EndpointIn, EndpointOut};
use embassy_usb::{Builder, msos};
use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use rmk_types::protocol::rynk::{RYNK_USB_INTERFACE_CLASS, RYNK_USB_INTERFACE_PROTOCOL, RYNK_USB_INTERFACE_SUBCLASS};

use super::HostSession;

#[cfg(feature = "_usb_high_speed")]
const RYNK_USB_MAX_PACKET_SIZE: usize = 512;
#[cfg(not(feature = "_usb_high_speed"))]
const RYNK_USB_MAX_PACKET_SIZE: usize = 64;

/// GUID WinUSB registers the Rynk interface under; Windows hosts open the
/// device node by it.
const DEVICE_INTERFACE_GUID: &str = "{CE60F742-A8DB-43C4-8B97-7C41B43CD4AA}";

pub(crate) type HostUsbReader<D> = BulkReader<<D as Driver<'static>>::EndpointOut>;

pub(crate) struct BulkReader<E> {
    ep: E,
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
        BulkReader {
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

impl<E> ErrorType for BulkReader<E> {
    type Error = ErrorKind;
}

impl<E: EndpointOut> Read for BulkReader<E> {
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
                &mut self.buf[..packet_size]
            };
            let len = self.ep.read_transfer(packet).await.map_err(|_| ErrorKind::Other)?;
            if !direct {
                // A topic can cancel the read. Keep the old packet consumed until the next one arrives.
                self.pos = 0;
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

#[cfg(test)]
mod tests {
    use core::task::Poll;

    use embassy_futures::poll_once;
    use embassy_usb::driver::{EndpointError, EndpointInfo, EndpointInterval, EndpointType};

    use super::*;

    struct TestEndpoint {
        packet: Option<u8>,
    }

    impl Endpoint for TestEndpoint {
        fn info(&self) -> EndpointInfo {
            EndpointInfo::new(1.into(), EndpointType::Bulk, 64, EndpointInterval::NONE)
        }

        async fn wait_enabled(&mut self) {}

        fn is_enabled(&self) -> bool {
            true
        }

        async fn set_stalled(&mut self, _: bool) {}

        fn is_stalled(&self) -> bool {
            false
        }
    }

    impl EndpointOut for TestEndpoint {
        async fn read_transfer(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
            let Some(byte) = self.packet.take() else {
                return core::future::pending().await;
            };
            buf[0] = byte;
            Ok(1)
        }
    }

    #[test]
    fn cancelling_a_buffered_read_does_not_replay_the_previous_packet() {
        let mut reader = BulkReader {
            ep: TestEndpoint { packet: Some(1) },
            buf: [0; RYNK_USB_MAX_PACKET_SIZE],
            pos: 0,
            len: 0,
        };
        // A buffer smaller than one USB packet forces the buffered read path.
        let mut buf = [0; 1];
        assert_eq!(poll_once(reader.read(&mut buf)), Poll::Ready(Ok(1)));
        assert_eq!(buf, [1]);

        // A topic wins the select and drops the pending read.
        assert!(poll_once(reader.read(&mut buf)).is_pending());

        reader.ep.packet = Some(2);
        assert_eq!(poll_once(reader.read(&mut buf)), Poll::Ready(Ok(1)));
        assert_eq!(buf, [2]);
    }
}
