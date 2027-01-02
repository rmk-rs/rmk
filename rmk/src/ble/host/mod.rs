//! BLE transport adapters for the active host configurator protocol.

#[cfg(feature = "rynk")]
mod rynk;
#[cfg(feature = "vial")]
mod vial;

#[cfg(feature = "rynk")]
pub(crate) type HostConnection<'a> = rynk::HostConnection<'a>;
#[cfg(feature = "vial")]
pub(crate) type HostConnection<'a> = vial::HostConnection<'a>;

/// Borrowed view of a GATT write payload (live `WriteEvent` or slice in tests).
pub(crate) trait GattWriteData {
    fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R;
}

impl<P: trouble_host::PacketPool> GattWriteData for trouble_host::gatt::WriteEvent<'_, '_, P> {
    fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        self.with_data(|_, data| f(data))
    }
}

#[cfg(test)]
impl GattWriteData for [u8] {
    fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        f(self)
    }
}

#[cfg(test)]
impl<const N: usize> GattWriteData for [u8; N] {
    fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        f(self.as_slice())
    }
}

/// Result of dispatching a GATT write to the active host protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GattWriteResult {
    /// The protocol consumed the write or rejected its payload.
    Handled,
    /// A notification subscription changed and the bonded CCCD table must be saved.
    CccdWrite,
    /// An HID control-point write should use the common suspend/resume handling.
    HidControlPoint,
    /// The handle does not belong to the active host protocol.
    Unhandled,
}
