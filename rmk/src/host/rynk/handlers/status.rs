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
    GetBatteryStatus, GetCurrentLayer, GetLedIndicator, GetMatrixState, GetSleepState, GetWpm,
};
use rmk_types::protocol::rynk::{MATRIX_BITMAP_SIZE, MatrixState, RynkError};
use rmk_types::sleep::SleepState;

use super::super::RynkService;
use super::Handle;
use crate::event::{BatteryStatusEvent, LedIndicatorEvent, SleepStateEvent, StateEvent, WpmEvent};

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

impl Handle<GetBatteryStatus> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<BatteryStatus, RynkError> {
        Ok(BatteryStatusEvent::current().0)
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
        Ok(WpmEvent::current().0)
    }
}

impl Handle<GetSleepState> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<SleepState, RynkError> {
        Ok(SleepStateEvent::current().0)
    }
}

impl Handle<GetLedIndicator> for RynkService<'_> {
    async fn handle(&self, _: ()) -> Result<LedIndicator, RynkError> {
        Ok(LedIndicatorEvent::current().0)
    }
}
