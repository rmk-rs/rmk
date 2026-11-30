//! USB DFU runtime interface for dongles: `DFU_DETACH` reboots into the bootloader.
//!
//! A dongle relays its keyboard's host protocol, so the Rynk/Vial bootloader
//! commands never reach it; this interface is how `dfu-util` and rmk-gui ask it
//! to leave. Having no keys, it honours the DETACH only for 30 s after plug-in.

use embassy_time::{Duration, Instant};
use embassy_usb::class::dfu::device::app_mode::{self, DfuState};
use embassy_usb::class::dfu::device::consts::DfuAttributes;
use embassy_usb::driver::Driver;
use embassy_usb::{Builder, msos};
use static_cell::StaticCell;

/// Bus-powered, so boot time is plug-in time.
const PLUG_WINDOW: Duration = Duration::from_secs(30);

/// GUID WinUSB registers the DFU runtime interface under. Chrome (WebUSB) and
/// nusb find a WinUSB function's device path through it; without one,
/// WebUSB's `claimInterface` never completes on Windows.
const DEVICE_INTERFACE_GUID: &str = "{289C94D7-FCC4-4C54-87E1-1E92C7A17CFE}";

struct Detach;

impl app_mode::Handler for Detach {
    fn enter_dfu(&mut self) {
        if Instant::now() <= Instant::MIN + PLUG_WINDOW {
            crate::boot::jump_to_bootloader()
        } else {
            info!("DFU_DETACH ignored: plug-in window over");
        }
    }
}

pub(crate) fn register<D: Driver<'static>>(builder: &mut Builder<'static, D>) {
    // A Vial dongle has no vendor interface to write the MS OS 2.0 header first.
    if builder.msos_writer().is_empty() {
        builder.msos_descriptor(msos::windows_version::WIN8_1, super::MSOS_VENDOR_CODE);
    }
    static STATE: StaticCell<DfuState<Detach>> = StaticCell::new();
    // `WILL_DETACH`: reset on DETACH itself; WebUSB and nusb on Windows cannot bus-reset.
    let state = STATE.init(DfuState::new(
        Detach,
        DfuAttributes::CAN_DOWNLOAD | DfuAttributes::WILL_DETACH,
        Duration::from_millis(1000),
    ));
    // WinUSB, so a browser or libusb can send the DETACH on Windows.
    app_mode::usb_dfu(builder, state, |func| {
        func.msos_feature(msos::CompatibleIdFeatureDescriptor::new("WINUSB", ""));
        func.msos_feature(msos::RegistryPropertyFeatureDescriptor::new(
            "DeviceInterfaceGUIDs",
            msos::PropertyData::RegMultiSz(&[DEVICE_INTERFACE_GUID]),
        ));
    });
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::Ordering;

    use embassy_usb::class::dfu::device::app_mode::Handler;

    use super::*;

    #[test]
    fn dongle_detach_is_only_available_during_the_plug_window() {
        let before = crate::boot::BOOTLOADER_JUMPS.load(Ordering::Relaxed);
        let clock = embassy_time::MockDriver::get();
        clock.reset();
        Detach.enter_dfu();
        clock.advance(PLUG_WINDOW + Duration::from_secs(1));
        Detach.enter_dfu();
        assert_eq!(crate::boot::BOOTLOADER_JUMPS.load(Ordering::Relaxed), before + 1);
    }
}
