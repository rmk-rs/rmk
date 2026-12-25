//! Expand tests for #[event(state)] macro.

use rmk_macro::event;

/// State event with explicit subscriber count
mod explicit_subs {
    use super::event;

    #[event(state, subs = 4)]
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    pub struct BatteryStatusEvent(pub u8);
}

/// State event with default subscriber count
mod default_subs {
    use super::event;

    #[event(state)]
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    pub struct SleepStateEvent(pub bool);
}
