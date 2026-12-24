#[cfg(feature = "async_matrix")]
use embassy_futures::select::select_array;
use embassy_time::{Duration, Timer};
use embedded_hal::digital::{InputPin, OutputPin};
use rmk_macro::input_device;

use crate::core_traits::Runnable;
pub use crate::debounce::KeyState;
use crate::debounce::{DebounceState, DebouncerTrait};
pub use crate::driver::gpio::MatrixInputPin;
use crate::event::{KeyboardEvent, publish_event_async};
use crate::input_device::InputDevice;
#[cfg(feature = "host_lock")]
pub use crate::keymap::MatrixState;
pub mod bidirectional_matrix;
pub mod direct_pin;
pub mod hc595_matrix;

/// MatrixTrait is the trait for keyboard matrix.
///
/// The keyboard matrix is a 2D matrix of keys that scans physical switches and tracks pressed states.
pub trait MatrixTrait<const ROW: usize, const COL: usize>: InputDevice {
    #[cfg(feature = "async_matrix")]
    async fn wait_for_key(&mut self);
}

pub trait RowPins<const COL2ROW: bool> {
    type RowPinsType;
}
pub trait ColPins<const COL2ROW: bool> {
    type ColPinsType;
}

pub trait MatrixOutputPins<Out: OutputPin> {
    fn get_output_pins(&self) -> &[Out];
    fn get_output_pins_mut(&mut self) -> &mut [Out];
}

pub trait MatrixInputPins<In: InputPin> {
    type InputStates: AsRef<[bool]>;

    fn get_input_pins(&self) -> &[In];
    fn get_input_pins_mut(&mut self) -> &mut [In];
    fn sample_input_pins(&mut self) -> Self::InputStates;
    #[cfg(feature = "async_matrix")]
    async fn wait_input_pins(&mut self);
}

/// Matrix is the physical pcb layout of the keyboard matrix.
pub struct Matrix<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const COL2ROW: bool,
    const ROW_OFFSET: usize = 0,
    const COL_OFFSET: usize = 0,
> where
    Self: RowPins<COL2ROW>,
    Self: ColPins<COL2ROW>,
{
    /// Row pins of the pcb matrix
    row_pins: <Self as RowPins<COL2ROW>>::RowPinsType,
    /// Column pins of the pcb matrix
    col_pins: <Self as ColPins<COL2ROW>>::ColPinsType,
    /// Debouncer
    debouncer: D,
    /// Pressed state for each key
    key_states: [[KeyState; ROW]; COL],
    /// Current scan pos: (out_idx, in_idx)
    scan_pos: (usize, usize),
    /// Re-scan needed flag
    #[cfg(feature = "async_matrix")]
    rescan_needed: bool,
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> RowPins<true> for Matrix<In, Out, D, ROW, COL, true, ROW_OFFSET, COL_OFFSET>
{
    type RowPinsType = [In; ROW];
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> RowPins<false> for Matrix<In, Out, D, ROW, COL, false, ROW_OFFSET, COL_OFFSET>
{
    type RowPinsType = [Out; ROW];
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> ColPins<false> for Matrix<In, Out, D, ROW, COL, false, ROW_OFFSET, COL_OFFSET>
{
    type ColPinsType = [In; COL];
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> ColPins<true> for Matrix<In, Out, D, ROW, COL, true, ROW_OFFSET, COL_OFFSET>
{
    type ColPinsType = [Out; COL];
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> MatrixOutputPins<Out> for Matrix<In, Out, D, ROW, COL, true, ROW_OFFSET, COL_OFFSET>
{
    fn get_output_pins(&self) -> &[Out] {
        &self.col_pins
    }

    fn get_output_pins_mut(&mut self) -> &mut [Out] {
        &mut self.col_pins
    }
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> MatrixOutputPins<Out> for Matrix<In, Out, D, ROW, COL, false, ROW_OFFSET, COL_OFFSET>
{
    fn get_output_pins(&self) -> &[Out] {
        &self.row_pins
    }

    fn get_output_pins_mut(&mut self) -> &mut [Out] {
        &mut self.row_pins
    }
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> MatrixInputPins<In> for Matrix<In, Out, D, ROW, COL, true, ROW_OFFSET, COL_OFFSET>
{
    type InputStates = [bool; ROW];

    fn get_input_pins(&self) -> &[In] {
        &self.row_pins
    }

    fn get_input_pins_mut(&mut self) -> &mut [In] {
        &mut self.row_pins
    }

    fn sample_input_pins(&mut self) -> Self::InputStates {
        self.row_pins
            .each_mut()
            .map(|in_pin| in_pin.is_high().ok().unwrap_or_default())
    }

    #[cfg(feature = "async_matrix")]
    async fn wait_input_pins(&mut self) {
        let futs = self.row_pins.each_mut().map(|input_pin| input_pin.wait_for_high());
        let _ = select_array(futs).await;
    }
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> MatrixInputPins<In> for Matrix<In, Out, D, ROW, COL, false, ROW_OFFSET, COL_OFFSET>
{
    type InputStates = [bool; COL];

    fn get_input_pins(&self) -> &[In] {
        &self.col_pins
    }

    fn get_input_pins_mut(&mut self) -> &mut [In] {
        &mut self.col_pins
    }

    fn sample_input_pins(&mut self) -> Self::InputStates {
        self.col_pins
            .each_mut()
            .map(|in_pin| in_pin.is_high().ok().unwrap_or_default())
    }

    #[cfg(feature = "async_matrix")]
    async fn wait_input_pins(&mut self) {
        let futs = self.col_pins.each_mut().map(|input_pin| input_pin.wait_for_high());
        let _ = select_array(futs).await;
    }
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const COL2ROW: bool,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> Matrix<In, Out, D, ROW, COL, COL2ROW, ROW_OFFSET, COL_OFFSET>
where
    Self: RowPins<COL2ROW>,
    Self: ColPins<COL2ROW>,
{
    const OUTPUT_PIN_NUM: usize = const { if COL2ROW { COL } else { ROW } };

    /// Create a matrix from input and output pins.
    pub fn new(
        row_pins: <Self as RowPins<COL2ROW>>::RowPinsType,
        col_pins: <Self as ColPins<COL2ROW>>::ColPinsType,
        debouncer: D,
    ) -> Self {
        Matrix {
            row_pins,
            col_pins,
            debouncer,
            key_states: [[KeyState::new(); ROW]; COL],
            scan_pos: (0, 0),
            #[cfg(feature = "async_matrix")]
            rescan_needed: false,
        }
    }
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const COL2ROW: bool,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> InputDevice for Matrix<In, Out, D, ROW, COL, COL2ROW, ROW_OFFSET, COL_OFFSET>
where
    Self: RowPins<COL2ROW>,
    Self: ColPins<COL2ROW>,
    Self: MatrixOutputPins<Out>,
    Self: MatrixInputPins<In>,
{
    type Event = KeyboardEvent;

    async fn read_event(&mut self) -> Self::Event {
        loop {
            let (out_idx_start, in_idx_start) = self.scan_pos;

            // Scan matrix and send report
            for out_idx in out_idx_start..Self::OUTPUT_PIN_NUM {
                // Select the matrix output and wait for the line to settle.
                if let Some(out_pin) = self.get_output_pins_mut().get_mut(out_idx) {
                    out_pin.set_high().ok();
                }
                // Wait at least 1 tick so low-frequency time drivers (e.g. 32.768 kHz) do not truncate to 0.
                let settle_delay = Duration::from_micros(5).max(Duration::from_ticks(1));
                #[cfg(not(feature = "std"))]
                embassy_time::block_for(settle_delay);
                #[cfg(feature = "std")]
                embassy_time::MockDriver::get().advance(settle_delay);

                // Sample all inputs first, then pull the output low so lines discharge during debouncing.
                let in_states = self.sample_input_pins();
                if let Some(out_pin) = self.get_output_pins_mut().get_mut(out_idx) {
                    out_pin.set_low().ok();
                }

                let in_start = if out_idx == out_idx_start { in_idx_start } else { 0 };

                for (in_idx, &in_pin_state) in in_states.as_ref().iter().enumerate().skip(in_start) {
                    // Check input pins and debounce
                    // Convert in_idx/out_idx to row_idx/col_idx based on COL2ROW
                    let (row_idx, col_idx) = if COL2ROW { (in_idx, out_idx) } else { (out_idx, in_idx) };
                    let debounce_state = self.debouncer.detect_change_with_debounce(
                        row_idx,
                        col_idx,
                        in_pin_state,
                        &self.key_states[col_idx][row_idx],
                    );

                    if let DebounceState::Debounced = debounce_state {
                        self.key_states[col_idx][row_idx].toggle_pressed();
                        self.scan_pos = (out_idx, in_idx);
                        #[cfg(feature = "async_matrix")]
                        {
                            self.rescan_needed = true;
                        }
                        return KeyboardEvent::key(
                            (row_idx + ROW_OFFSET) as u8,
                            (col_idx + COL_OFFSET) as u8,
                            self.key_states[col_idx][row_idx].pressed,
                        );
                    }

                    // If there's key still pressed, always refresh the self.scan_start
                    #[cfg(feature = "async_matrix")]
                    if self.key_states[col_idx][row_idx].pressed || matches!(debounce_state, DebounceState::InProgress)
                    {
                        self.rescan_needed = true;
                    }
                }
            }

            #[cfg(feature = "async_matrix")]
            {
                if self.rescan_needed {
                    // Bound active polling while retaining GPIO-only wake when idle.
                    Timer::after_micros(u64::from(crate::MATRIX_SCAN_INTERVAL_US)).await;
                }
                if !self.rescan_needed {
                    self.wait_for_key().await;
                    // A spurious level or immediate I/O error must still yield.
                    embassy_futures::yield_now().await;
                }
                self.rescan_needed = false;
            }
            #[cfg(not(feature = "async_matrix"))]
            Timer::after_micros(u64::from(crate::MATRIX_SCAN_INTERVAL_US)).await;
            self.scan_pos = (0, 0);
        }
    }
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const COL2ROW: bool,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> Runnable for Matrix<In, Out, D, ROW, COL, COL2ROW, ROW_OFFSET, COL_OFFSET>
where
    Self: RowPins<COL2ROW>,
    Self: ColPins<COL2ROW>,
    Self: MatrixOutputPins<Out>,
    Self: MatrixInputPins<In>,
{
    async fn run(&mut self) -> ! {
        loop {
            let event = self.read_event().await;
            publish_event_async(event).await;
        }
    }
}

impl<
    In: MatrixInputPin,
    Out: OutputPin,
    D: DebouncerTrait<ROW, COL>,
    const ROW: usize,
    const COL: usize,
    const COL2ROW: bool,
    const ROW_OFFSET: usize,
    const COL_OFFSET: usize,
> MatrixTrait<ROW, COL> for Matrix<In, Out, D, ROW, COL, COL2ROW, ROW_OFFSET, COL_OFFSET>
where
    Self: RowPins<COL2ROW>,
    Self: ColPins<COL2ROW>,
    Self: MatrixOutputPins<Out>,
    Self: MatrixInputPins<In>,
{
    #[cfg(feature = "async_matrix")]
    async fn wait_for_key(&mut self) {
        // First, set all output pins to high
        for out in self.get_output_pins_mut().iter_mut() {
            out.set_high().ok();
        }

        // Wait for any key press
        self.wait_input_pins().await;

        // Set all output pins back to low
        for out in self.get_output_pins_mut().iter_mut() {
            out.set_low().ok();
        }
    }
}

#[input_device(publish = KeyboardEvent)]
pub struct TestMatrix<const ROW: usize, const COL: usize> {
    last: bool,
}
impl<const ROW: usize, const COL: usize> Default for TestMatrix<ROW, COL> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const ROW: usize, const COL: usize> TestMatrix<ROW, COL> {
    pub fn new() -> Self {
        Self { last: false }
    }

    async fn read_keyboard_event(&mut self) -> KeyboardEvent {
        if self.last {
            embassy_time::Timer::after_millis(100).await;
        } else {
            embassy_time::Timer::after_secs(5).await;
        }
        self.last = !self.last;
        KeyboardEvent::key(0, 0, self.last)
    }
}

impl<const ROW: usize, const COL: usize> MatrixTrait<ROW, COL> for TestMatrix<ROW, COL> {
    #[cfg(feature = "async_matrix")]
    async fn wait_for_key(&mut self) {}
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::RefCell;
    use core::convert::Infallible;
    use std::rc::Rc;
    use std::vec::Vec;

    use embassy_time::{Duration, Instant};
    use embedded_hal::digital::{ErrorType, InputPin, OutputPin};

    use super::{DebounceState, DebouncerTrait, InputDevice, KeyState, Matrix};
    use crate::event::KeyboardEvent;
    use crate::test_support::test_block_on;

    #[derive(Debug, PartialEq, Eq)]
    enum Op {
        OutHigh(usize),
        OutLow(usize),
        InRead(usize),
        Debounce(usize, usize, bool),
    }

    struct SharedState<const ROW: usize, const COL: usize> {
        col2row: bool,
        active_out: Option<usize>,
        pressed: [[bool; COL]; ROW],
        trace: Vec<(Op, Instant)>,
    }

    struct TraceOutPin<const ROW: usize, const COL: usize> {
        idx: usize,
        state: Rc<RefCell<SharedState<ROW, COL>>>,
    }

    impl<const ROW: usize, const COL: usize> ErrorType for TraceOutPin<ROW, COL> {
        type Error = Infallible;
    }

    impl<const ROW: usize, const COL: usize> OutputPin for TraceOutPin<ROW, COL> {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            let mut state = self.state.borrow_mut();
            if state.active_out == Some(self.idx) {
                state.active_out = None;
            }
            state.trace.push((Op::OutLow(self.idx), Instant::now()));
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Self::Error> {
            let mut state = self.state.borrow_mut();
            state.active_out = Some(self.idx);
            state.trace.push((Op::OutHigh(self.idx), Instant::now()));
            Ok(())
        }
    }

    struct TraceInPin<const ROW: usize, const COL: usize> {
        idx: usize,
        state: Rc<RefCell<SharedState<ROW, COL>>>,
    }

    impl<const ROW: usize, const COL: usize> ErrorType for TraceInPin<ROW, COL> {
        type Error = Infallible;
    }

    impl<const ROW: usize, const COL: usize> InputPin for TraceInPin<ROW, COL> {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            let mut state = self.state.borrow_mut();
            state.trace.push((Op::InRead(self.idx), Instant::now()));
            let high = match state.active_out {
                Some(out_idx) if state.col2row => state.pressed[self.idx][out_idx],
                Some(out_idx) => state.pressed[out_idx][self.idx],
                None => false,
            };
            Ok(high)
        }

        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(!self.is_high()?)
        }
    }

    #[cfg(feature = "async_matrix")]
    impl<const ROW: usize, const COL: usize> embedded_hal_async::digital::Wait for TraceInPin<ROW, COL> {
        async fn wait_for_high(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn wait_for_low(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn wait_for_rising_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn wait_for_falling_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn wait_for_any_edge(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    struct TraceDebouncer<const ROW: usize, const COL: usize> {
        state: Rc<RefCell<SharedState<ROW, COL>>>,
    }

    impl<const ROW: usize, const COL: usize> DebouncerTrait<ROW, COL> for TraceDebouncer<ROW, COL> {
        fn detect_change_with_debounce(
            &mut self,
            row_idx: usize,
            col_idx: usize,
            key_active: bool,
            key_state: &KeyState,
        ) -> DebounceState {
            let mut state = self.state.borrow_mut();
            assert_eq!(
                state.active_out, None,
                "output pin must be pulled low before debouncing"
            );
            state
                .trace
                .push((Op::Debounce(row_idx, col_idx, key_active), Instant::now()));
            if key_active != key_state.pressed {
                DebounceState::Debounced
            } else {
                DebounceState::Ignored
            }
        }
    }

    #[test]
    fn matrix_waits_for_output_settling_and_releases_before_debouncing() {
        let state = Rc::new(RefCell::new(SharedState {
            col2row: true,
            active_out: None,
            pressed: [[false, true], [true, false]],
            trace: Vec::new(),
        }));
        let row_pins = [
            TraceInPin {
                idx: 0,
                state: Rc::clone(&state),
            },
            TraceInPin {
                idx: 1,
                state: Rc::clone(&state),
            },
        ];
        let col_pins = [
            TraceOutPin {
                idx: 0,
                state: Rc::clone(&state),
            },
            TraceOutPin {
                idx: 1,
                state: Rc::clone(&state),
            },
        ];
        let mut matrix = Matrix::<_, _, _, 2, 2, true>::new(
            row_pins,
            col_pins,
            TraceDebouncer {
                state: Rc::clone(&state),
            },
        );
        let min_settle = Duration::from_micros(5).max(Duration::from_ticks(1));

        test_block_on(async {
            let first = matrix.read_event().await;
            assert_eq!(first, KeyboardEvent::key(1, 0, true));

            {
                let trace = &state.borrow().trace;
                let ops: Vec<&Op> = trace.iter().map(|(op, _)| op).collect();
                assert_eq!(
                    ops,
                    std::vec![
                        &Op::OutHigh(0),
                        &Op::InRead(0),
                        &Op::InRead(1),
                        &Op::OutLow(0),
                        &Op::Debounce(0, 0, false),
                        &Op::Debounce(1, 0, true),
                    ]
                );
                assert!(trace[1].1 - trace[0].1 >= min_settle);
            }

            state.borrow_mut().trace.clear();

            let second = matrix.read_event().await;
            assert_eq!(second, KeyboardEvent::key(0, 1, true));

            let trace = &state.borrow().trace;
            let ops: Vec<&Op> = trace.iter().map(|(op, _)| op).collect();
            assert_eq!(
                ops,
                std::vec![
                    &Op::OutHigh(0),
                    &Op::InRead(0),
                    &Op::InRead(1),
                    &Op::OutLow(0),
                    &Op::Debounce(1, 0, true),
                    &Op::OutHigh(1),
                    &Op::InRead(0),
                    &Op::InRead(1),
                    &Op::OutLow(1),
                    &Op::Debounce(0, 1, true),
                ]
            );
            assert!(trace[1].1 - trace[0].1 >= min_settle);
            assert!(trace[6].1 - trace[5].1 >= min_settle);
        });
    }

    #[test]
    fn matrix_row2col_waits_for_output_settling_and_releases_before_debouncing() {
        let state = Rc::new(RefCell::new(SharedState {
            col2row: false,
            active_out: None,
            pressed: [[false, true], [false, false]],
            trace: Vec::new(),
        }));
        let row_pins = [
            TraceOutPin {
                idx: 0,
                state: Rc::clone(&state),
            },
            TraceOutPin {
                idx: 1,
                state: Rc::clone(&state),
            },
        ];
        let col_pins = [
            TraceInPin {
                idx: 0,
                state: Rc::clone(&state),
            },
            TraceInPin {
                idx: 1,
                state: Rc::clone(&state),
            },
        ];
        let mut matrix = Matrix::<_, _, _, 2, 2, false>::new(
            row_pins,
            col_pins,
            TraceDebouncer {
                state: Rc::clone(&state),
            },
        );
        let min_settle = Duration::from_micros(5).max(Duration::from_ticks(1));

        test_block_on(async {
            let ev = matrix.read_event().await;
            assert_eq!(ev, KeyboardEvent::key(0, 1, true));

            let trace = &state.borrow().trace;
            let ops: Vec<&Op> = trace.iter().map(|(op, _)| op).collect();
            assert_eq!(
                ops,
                std::vec![
                    &Op::OutHigh(0),
                    &Op::InRead(0),
                    &Op::InRead(1),
                    &Op::OutLow(0),
                    &Op::Debounce(0, 0, false),
                    &Op::Debounce(0, 1, true),
                ]
            );
            assert!(trace[1].1 - trace[0].1 >= min_settle);
        });
    }
}
