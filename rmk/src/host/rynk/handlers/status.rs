//! Status handlers — current layer, matrix bitmap, battery, peripheral status,
//! plus the live getters for WPM / sleep / LED. Each value is read from its
//! producer-owned current-value accessor, not a host-side cache.

use rmk_types::battery::BatteryStatus;
use rmk_types::led_indicator::LedIndicator;
#[cfg(feature = "split")]
use rmk_types::protocol::rynk::PeripheralStatus;
#[cfg(feature = "split")]
use rmk_types::protocol::rynk::command::GetPeripheralStatus;
use rmk_types::protocol::rynk::command::{
    GetBatteryStatus, GetCurrentLayer, GetLedIndicator, GetMatrixState, GetSleepState, GetWpm, MatrixTest,
};
use rmk_types::protocol::rynk::{MATRIX_BITMAP_SIZE, MatrixState, MatrixTestMode, MatrixTestState, RynkError};

use super::super::{HostLock, RynkService};
use super::Handle;

impl Handle<GetCurrentLayer> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<u8, RynkError> {
        Ok(self.ctx.active_layer())
    }
}

impl Handle<GetMatrixState> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<MatrixState, RynkError> {
        // Sized for the maximum supported matrix — host slices it down
        // using num_rows / num_cols from `DeviceCapabilities`.
        let mut bitmap: heapless::Vec<u8, MATRIX_BITMAP_SIZE> = heapless::Vec::new();
        bitmap.resize_default(MATRIX_BITMAP_SIZE).expect("bitmap size matches");

        // The dispatch gate prevents locked matrix reads.
        self.ctx.read_matrix_state(&mut bitmap);

        Ok(MatrixState { pressed_bitmap: bitmap })
    }
}

impl Handle<MatrixTest> for HostLock<'_> {
    async fn handle(&self, mode: MatrixTestMode) -> Result<MatrixTestState, RynkError> {
        let mut capture = self.matrix_capture.borrow_mut();
        if mode == MatrixTestMode::Start {
            if let Some(capture) = capture.as_ref() {
                capture.reset();
            } else {
                *capture = Some(self.keymap().start_matrix_capture().ok_or(RynkError::Busy)?);
            }
        }

        let mut pressed = heapless::Vec::new();
        let mut tested = heapless::Vec::new();
        if let Some(active) = capture.as_ref() {
            pressed.resize_default(MATRIX_BITMAP_SIZE).expect("bitmap size matches");
            tested.resize_default(MATRIX_BITMAP_SIZE).expect("bitmap size matches");
            active.read(&mut pressed, &mut tested);
        } else if mode == MatrixTestMode::Sample {
            return Err(RynkError::Invalid);
        }
        if mode == MatrixTestMode::Stop {
            capture.take();
        }

        Ok(MatrixTestState {
            pressed: MatrixState {
                pressed_bitmap: pressed,
            },
            tested: MatrixState { pressed_bitmap: tested },
        })
    }
}

impl Handle<GetBatteryStatus> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<BatteryStatus, RynkError> {
        Ok(self.ctx.battery_status())
    }
}

/// `Cmd::GetPeripheralStatus` — payload is a peripheral slot id. Answers from
/// the snapshot in [`crate::state::current_peripheral_status`].
#[cfg(feature = "split")]
impl Handle<GetPeripheralStatus> for RynkService<'_> {
    async fn handle(&self, id: u8) -> Result<PeripheralStatus, RynkError> {
        crate::state::current_peripheral_status(id as usize).ok_or(RynkError::Invalid)
    }
}

impl Handle<GetWpm> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<u16, RynkError> {
        Ok(crate::processor::builtin::wpm::current_wpm())
    }
}

impl Handle<GetSleepState> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<bool, RynkError> {
        Ok(crate::state::current_sleep_state())
    }
}

impl Handle<GetLedIndicator> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<LedIndicator, RynkError> {
        Ok(self.ctx.led_indicator())
    }
}
