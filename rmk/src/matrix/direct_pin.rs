use embassy_time::Timer;
use rmk_macro::input_device;
#[cfg(feature = "async_matrix")]
use {core::future::pending, embassy_futures::select::select_array};

use super::MatrixTrait;
#[cfg(feature = "async_matrix")]
use super::wait_armed;
use crate::debounce::{DebounceState, DebouncerTrait, KeyState};
use crate::driver::gpio::MatrixInputPin;
use crate::event::KeyboardEvent;
#[cfg(feature = "async_matrix")]
use crate::state::NotReadyForSystemOff;

/// DirectPinMartex only has input pins.
#[input_device(publish = KeyboardEvent)]
pub struct DirectPinMatrix<
    In: MatrixInputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const SIZE: usize,
    const ROW_OFFSET: usize = 0,
    const COL_OFFSET: usize = 0,
> {
    /// Input pins of the pcb matrix
    direct_pins: [[Option<In>; COL]; ROW],
    /// Debouncer
    debouncer: D,
    /// Pressed state for each key
    key_states: [[KeyState; COL]; ROW],
    /// Re-scan needed flag
    #[cfg(feature = "async_matrix")]
    rescan_needed: bool,
    /// Pin active level
    low_active: bool,
    /// Current scan pos: (row_idx, col_idx)
    scan_pos: (usize, usize),
    /// Held unless the matrix waits in `wait_for_key` with its pins armed.
    #[cfg(feature = "async_matrix")]
    not_ready: Option<NotReadyForSystemOff>,
}

impl<
    In: MatrixInputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const SIZE: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> DirectPinMatrix<In, D, ROW, COL, SIZE, ROW_OFFSET, COL_OFFSET>
{
    /// Create a matrix from input and output pins.
    pub fn new(direct_pins: [[Option<In>; COL]; ROW], debouncer: D, low_active: bool) -> Self {
        DirectPinMatrix {
            direct_pins,
            debouncer,
            key_states: [[KeyState::new(); COL]; ROW],
            #[cfg(feature = "async_matrix")]
            rescan_needed: false,
            low_active,
            scan_pos: (0, 0),
            #[cfg(feature = "async_matrix")]
            not_ready: Some(NotReadyForSystemOff::acquire()),
        }
    }
}

impl<
    In: MatrixInputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const SIZE: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> DirectPinMatrix<In, D, ROW, COL, SIZE, ROW_OFFSET, COL_OFFSET>
{
    /// Read a keyboard event from the direct pin matrix.
    /// This method is called by the generated InputDevice implementation.
    async fn read_keyboard_event(&mut self) -> KeyboardEvent {
        loop {
            let (row_idx_start, col_idx_start) = self.scan_pos;

            // Scan matrix and send report
            for row_idx in row_idx_start..self.direct_pins.len() {
                let pins_row = self.direct_pins.get_mut(row_idx).unwrap();
                let col_start = if row_idx == row_idx_start { col_idx_start } else { 0 };
                for col_idx in col_start..pins_row.len() {
                    let direct_pin = pins_row.get_mut(col_idx).unwrap();
                    if let Some(direct_pin) = direct_pin {
                        let pin_state = if self.low_active {
                            direct_pin.is_low().ok().unwrap_or_default()
                        } else {
                            direct_pin.is_high().ok().unwrap_or_default()
                        };

                        let key_state = &mut self.key_states[row_idx][col_idx];
                        let debounce_state = self
                            .debouncer
                            .detect_change_with_debounce(row_idx, col_idx, pin_state, key_state);

                        if let DebounceState::Debounced = debounce_state {
                            key_state.toggle_pressed();
                            let pressed = key_state.pressed;

                            self.scan_pos = (row_idx, col_idx);
                            #[cfg(feature = "async_matrix")]
                            {
                                self.rescan_needed = true;
                            }
                            return KeyboardEvent::key(
                                (row_idx + ROW_OFFSET) as u8,
                                (col_idx + COL_OFFSET) as u8,
                                pressed,
                            );
                        }

                        #[cfg(feature = "async_matrix")]
                        if key_state.pressed || matches!(debounce_state, DebounceState::InProgress) {
                            self.rescan_needed = true;
                        }
                    }
                }
            }

            self.scan_pos = (0, 0);

            #[cfg(feature = "async_matrix")]
            if self.rescan_needed {
                self.rescan_needed = false;
            } else {
                self.wait_for_key().await;
                embassy_futures::yield_now().await;
                continue;
            }

            Timer::after_micros(u64::from(crate::MATRIX_SCAN_INTERVAL_US)).await;
        }
    }
}

impl<
    In: MatrixInputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const SIZE: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> MatrixTrait<ROW, COL> for DirectPinMatrix<In, D, ROW, COL, SIZE, ROW_OFFSET, COL_OFFSET>
{
    #[cfg(feature = "async_matrix")]
    async fn wait_for_key(&mut self) {
        info!("Waiting for active level");

        let low_active = self.low_active;
        let wait = select_array(self.direct_pins.each_mut().map(|direct_pins_row| {
            let row_futs = direct_pins_row.each_mut().map(|direct_pin| async move {
                match (direct_pin, low_active) {
                    (Some(direct_pin), true) => {
                        let _ = direct_pin.wait_for_low().await;
                    }
                    (Some(direct_pin), false) => {
                        let _ = direct_pin.wait_for_high().await;
                    }
                    (None, _) => pending().await,
                }
            });
            select_array(row_futs)
        }));
        wait_armed(&mut self.not_ready, wait).await;
    }
}
