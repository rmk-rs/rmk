//! Process keyboard events and schedule periodic work or state-dependent timeouts.
//!
//! Use `#[processor]` to generate event handling and the run loop.
//! Implement [`DeadlineProcessor`] to supply deadline behavior.
//! Implement [`Runnable`](crate::core_traits::Runnable) yourself when you need a different run loop.

pub mod builtin;

pub use crate::core_traits::{DeadlineProcessor, PollingProcessor, Processor};

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use core::pin::pin;

    use embassy_time::{Duration, Instant, MockDriver};
    use futures::poll;
    use rmk_macro::processor;

    use super::DeadlineProcessor;
    use crate::core_traits::Runnable;
    use crate::test_support::test_block_on;

    #[processor(poll_interval = 100, deadline)]
    struct Timed<'a> {
        due: Option<Instant>,
        deadlines: &'a Cell<u8>,
        polls: &'a Cell<u8>,
    }

    impl DeadlineProcessor for Timed<'_> {
        fn deadline(&self) -> Option<Instant> {
            self.due
        }

        async fn on_deadline(&mut self) {
            self.deadlines.set(self.deadlines.get() + 1);
            self.due = None;
        }
    }

    impl Timed<'_> {
        async fn poll(&mut self) {
            self.polls.set(self.polls.get() + 1);
            self.due = Some(Instant::now() + Duration::from_millis(20));
        }
    }

    #[test]
    fn polling_rearms_deadlines_and_due_deadlines_precede_ticks() {
        test_block_on(async {
            let deadlines = Cell::new(0);
            let polls = Cell::new(0);
            let mut processor = Timed {
                due: Some(Instant::from_millis(100)),
                deadlines: &deadlines,
                polls: &polls,
            };
            let mut run = pin!(processor.run());
            assert!(poll!(run.as_mut()).is_pending());
            for (at, expected) in [(50, (0, 0)), (100, (1, 1)), (120, (2, 1)), (200, (2, 2)), (220, (3, 2))] {
                MockDriver::get().advance(Duration::from_millis(at - Instant::now().as_millis()));
                assert!(poll!(run.as_mut()).is_pending());
                assert!(poll!(run.as_mut()).is_pending());
                assert_eq!((deadlines.get(), polls.get()), expected, "at {at} ms");
            }
        });
    }
}
