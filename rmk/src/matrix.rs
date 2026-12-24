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
        core::array::from_fn(|i| self.row_pins[i].is_high().ok().unwrap_or_default())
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
        core::array::from_fn(|i| self.col_pins[i].is_high().ok().unwrap_or_default())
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

    async fn read_event_with_settle(&mut self, mut settle: impl FnMut()) -> KeyboardEvent
    where
        Self: MatrixOutputPins<Out>,
        Self: MatrixInputPins<In>,
    {
        loop {
            let (out_idx_start, in_idx_start) = self.scan_pos;

            // Scan matrix and send report
            for out_idx in out_idx_start..Self::OUTPUT_PIN_NUM {
                // Select the matrix output and wait for the line to settle.
                if let Some(out_pin) = self.get_output_pins_mut().get_mut(out_idx) {
                    out_pin.set_high().ok();
                }
                settle();

                // Sample all inputs first, then pull the output low so lines discharge during debouncing.
                let in_states = self.sample_input_pins();
                if let Some(out_pin) = self.get_output_pins_mut().get_mut(out_idx) {
                    out_pin.set_low().ok();
                }

                let in_start = if out_idx == out_idx_start { in_idx_start } else { 0 };
                let in_states = in_states.as_ref();

                for (in_idx, &in_pin_state) in in_states.iter().enumerate().skip(in_start) {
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
                        self.scan_pos = if in_idx + 1 < in_states.len() {
                            (out_idx, in_idx + 1)
                        } else {
                            (out_idx + 1, 0)
                        };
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
> InputDevice for Matrix<In, Out, D, ROW, COL, COL2ROW, ROW_OFFSET, COL_OFFSET>
where
    Self: RowPins<COL2ROW>,
    Self: ColPins<COL2ROW>,
    Self: MatrixOutputPins<Out>,
    Self: MatrixInputPins<In>,
{
    type Event = KeyboardEvent;

    fn read_event(&mut self) -> impl core::future::Future<Output = Self::Event> {
        self.read_event_with_settle(|| {
            embassy_time::block_for(Duration::from_micros(5) + Duration::from_ticks(1));
        })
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

    use embedded_hal::digital::{ErrorType, InputPin, OutputPin};

    use super::{ColPins, DebounceState, DebouncerTrait, KeyState, Matrix, RowPins};
    use crate::event::KeyboardEvent;
    use crate::test_support::test_block_on;

    #[derive(Debug, PartialEq, Eq)]
    enum Op {
        OutHigh(usize),
        Settle,
        OutLow(usize),
        InRead(usize),
        Debounce(usize, usize, bool),
    }

    struct Trace {
        col2row: bool,
        active_out: Option<usize>,
        pressed: [[bool; 2]; 2],
        ops: Vec<Op>,
    }

    struct TracePin(usize, Rc<RefCell<Trace>>);

    impl ErrorType for TracePin {
        type Error = Infallible;
    }

    impl OutputPin for TracePin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            let mut t = self.1.borrow_mut();
            if t.active_out == Some(self.0) {
                t.active_out = None;
            }
            t.ops.push(Op::OutLow(self.0));
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Self::Error> {
            let mut t = self.1.borrow_mut();
            t.active_out = Some(self.0);
            t.ops.push(Op::OutHigh(self.0));
            Ok(())
        }
    }

    impl InputPin for TracePin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            let mut t = self.1.borrow_mut();
            t.ops.push(Op::InRead(self.0));
            Ok(match t.active_out {
                Some(out) if t.col2row => t.pressed[self.0][out],
                Some(out) => t.pressed[out][self.0],
                None => false,
            })
        }

        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(!self.is_high()?)
        }
    }

    #[cfg(feature = "async_matrix")]
    impl embedded_hal_async::digital::Wait for TracePin {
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

    struct TraceDebouncer(Rc<RefCell<Trace>>);

    impl DebouncerTrait<2, 2> for TraceDebouncer {
        fn detect_change_with_debounce(
            &mut self,
            row_idx: usize,
            col_idx: usize,
            key_active: bool,
            key_state: &KeyState,
        ) -> DebounceState {
            let mut t = self.0.borrow_mut();
            assert_eq!(t.active_out, None, "output pin must be low before debouncing");
            t.ops.push(Op::Debounce(row_idx, col_idx, key_active));
            if key_active != key_state.pressed {
                DebounceState::Debounced
            } else {
                DebounceState::Ignored
            }
        }
    }

    fn test_matrix<const COL2ROW: bool>(
        pressed: [[bool; 2]; 2],
    ) -> (
        Matrix<TracePin, TracePin, TraceDebouncer, 2, 2, COL2ROW>,
        Rc<RefCell<Trace>>,
    )
    where
        Matrix<TracePin, TracePin, TraceDebouncer, 2, 2, COL2ROW>:
            RowPins<COL2ROW, RowPinsType = [TracePin; 2]> + ColPins<COL2ROW, ColPinsType = [TracePin; 2]>,
    {
        let trace = Rc::new(RefCell::new(Trace {
            col2row: COL2ROW,
            active_out: None,
            pressed,
            ops: Vec::new(),
        }));
        let rows = core::array::from_fn(|i| TracePin(i, Rc::clone(&trace)));
        let cols = core::array::from_fn(|i| TracePin(i, Rc::clone(&trace)));
        (Matrix::new(rows, cols, TraceDebouncer(Rc::clone(&trace))), trace)
    }

    #[test]
    fn matrix_settles_releases_early_and_advances_scan_pos() {
        let (mut matrix, trace) = test_matrix::<true>([[false, true], [true, true]]);
        let settle = || trace.borrow_mut().ops.push(Op::Settle);

        test_block_on(async {
            // (1, 0) finishes col 0, so resuming moves straight to col 1.
            assert_eq!(
                matrix.read_event_with_settle(settle).await,
                KeyboardEvent::key(1, 0, true)
            );
            assert_eq!(
                trace.borrow().ops,
                std::vec![
                    Op::OutHigh(0),
                    Op::Settle,
                    Op::InRead(0),
                    Op::InRead(1),
                    Op::OutLow(0),
                    Op::Debounce(0, 0, false),
                    Op::Debounce(1, 0, true),
                ]
            );
            trace.borrow_mut().ops.clear();

            // (0, 1) starts on col 1 without re-selecting col 0.
            assert_eq!(
                matrix.read_event_with_settle(settle).await,
                KeyboardEvent::key(0, 1, true)
            );
            assert_eq!(
                trace.borrow().ops,
                std::vec![
                    Op::OutHigh(1),
                    Op::Settle,
                    Op::InRead(0),
                    Op::InRead(1),
                    Op::OutLow(1),
                    Op::Debounce(0, 1, true),
                ]
            );
            trace.borrow_mut().ops.clear();

            // (1, 1) resumes mid-column without re-debouncing (0, 1).
            assert_eq!(
                matrix.read_event_with_settle(settle).await,
                KeyboardEvent::key(1, 1, true)
            );
            assert_eq!(
                trace.borrow().ops,
                std::vec![
                    Op::OutHigh(1),
                    Op::Settle,
                    Op::InRead(0),
                    Op::InRead(1),
                    Op::OutLow(1),
                    Op::Debounce(1, 1, true),
                ]
            );
        });
    }

    #[test]
    fn matrix_row2col_settles_and_releases_before_debouncing() {
        let (mut matrix, trace) = test_matrix::<false>([[false, true], [false, false]]);
        let settle = || trace.borrow_mut().ops.push(Op::Settle);

        test_block_on(async {
            assert_eq!(
                matrix.read_event_with_settle(settle).await,
                KeyboardEvent::key(0, 1, true)
            );
            assert_eq!(
                trace.borrow().ops,
                std::vec![
                    Op::OutHigh(0),
                    Op::Settle,
                    Op::InRead(0),
                    Op::InRead(1),
                    Op::OutLow(0),
                    Op::Debounce(0, 0, false),
                    Op::Debounce(0, 1, true),
                ]
            );
        });
    }
}
