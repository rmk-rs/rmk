//! Expand tests for #[event(state)] macro.
use rmk_macro::event;
/// State event with explicit subscriber count
mod explicit_subs {
    use super::event;
    pub struct BatteryStatusEvent(pub u8);
    #[automatically_derived]
    #[doc(hidden)]
    unsafe impl ::core::clone::TrivialClone for BatteryStatusEvent {}
    #[automatically_derived]
    impl ::core::clone::Clone for BatteryStatusEvent {
        #[inline]
        fn clone(&self) -> Self {
            let _: ::core::clone::AssertParamIsClone<u8>;
            *self
        }
    }
    #[automatically_derived]
    impl ::core::marker::Copy for BatteryStatusEvent {}
    #[automatically_derived]
    impl ::core::default::Default for BatteryStatusEvent {
        #[inline]
        fn default() -> Self {
            BatteryStatusEvent(::core::default::Default::default())
        }
    }
    #[automatically_derived]
    impl ::core::marker::StructuralPartialEq for BatteryStatusEvent {}
    #[automatically_derived]
    impl ::core::cmp::PartialEq for BatteryStatusEvent {
        #[inline]
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    #[automatically_derived]
    impl ::core::cmp::Eq for BatteryStatusEvent {
        #[inline]
        #[doc(hidden)]
        #[coverage(off)]
        fn assert_fields_are_eq(&self) {
            let _: ::core::cmp::AssertParamIsEq<u8>;
        }
    }
    #[doc(hidden)]
    static BATTERY_STATUS_EVENT_EVENT_WATCH: ::embassy_sync::watch::Watch<
        ::rmk::RawMutex,
        BatteryStatusEvent,
        { 4 },
    > = ::embassy_sync::watch::Watch::new();
    impl ::rmk::event::PublishableEvent for BatteryStatusEvent {
        type Publisher = ::embassy_sync::watch::Sender<
            'static,
            ::rmk::RawMutex,
            BatteryStatusEvent,
            { 4 },
        >;
        const PUBLISH_IS_NOOP: bool = false;
        fn publisher() -> Self::Publisher {
            BATTERY_STATUS_EVENT_EVENT_WATCH.sender()
        }
    }
    impl ::rmk::event::SubscribableEvent for BatteryStatusEvent {
        type Subscriber = ::embassy_sync::watch::Receiver<
            'static,
            ::rmk::RawMutex,
            BatteryStatusEvent,
            { 4 },
        >;
        fn subscriber() -> Self::Subscriber {
            let mut receiver = BATTERY_STATUS_EVENT_EVENT_WATCH
                .receiver()
                .expect(
                    "Failed to create subscriber for BatteryStatusEvent. The \'subs\' limit has been exceeded. Increase \'subs\' for this event in keyboard.toml [event] (or #[event(state, subs = N)] for custom state events).",
                );
            let _ = receiver.try_get();
            receiver
        }
    }
    impl ::rmk::event::AsyncPublishableEvent for BatteryStatusEvent {
        type AsyncPublisher = ::embassy_sync::watch::Sender<
            'static,
            ::rmk::RawMutex,
            BatteryStatusEvent,
            { 4 },
        >;
        fn publisher_async() -> Result<
            Self::AsyncPublisher,
            ::embassy_sync::pubsub::Error,
        > {
            Ok(BATTERY_STATUS_EVENT_EVENT_WATCH.sender())
        }
    }
    impl ::rmk::event::StateEvent for BatteryStatusEvent {
        fn current() -> Self {
            BATTERY_STATUS_EVENT_EVENT_WATCH.try_get().unwrap_or_default()
        }
    }
}
/// State event with default subscriber count
mod default_subs {
    use super::event;
    pub struct SleepStateEvent(pub bool);
    #[automatically_derived]
    #[doc(hidden)]
    unsafe impl ::core::clone::TrivialClone for SleepStateEvent {}
    #[automatically_derived]
    impl ::core::clone::Clone for SleepStateEvent {
        #[inline]
        fn clone(&self) -> Self {
            let _: ::core::clone::AssertParamIsClone<bool>;
            *self
        }
    }
    #[automatically_derived]
    impl ::core::marker::Copy for SleepStateEvent {}
    #[automatically_derived]
    impl ::core::default::Default for SleepStateEvent {
        #[inline]
        fn default() -> Self {
            SleepStateEvent(::core::default::Default::default())
        }
    }
    #[automatically_derived]
    impl ::core::marker::StructuralPartialEq for SleepStateEvent {}
    #[automatically_derived]
    impl ::core::cmp::PartialEq for SleepStateEvent {
        #[inline]
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    #[automatically_derived]
    impl ::core::cmp::Eq for SleepStateEvent {
        #[inline]
        #[doc(hidden)]
        #[coverage(off)]
        fn assert_fields_are_eq(&self) {
            let _: ::core::cmp::AssertParamIsEq<bool>;
        }
    }
    #[doc(hidden)]
    static SLEEP_STATE_EVENT_EVENT_WATCH: ::embassy_sync::watch::Watch<
        ::rmk::RawMutex,
        SleepStateEvent,
        { 4 },
    > = ::embassy_sync::watch::Watch::new();
    impl ::rmk::event::PublishableEvent for SleepStateEvent {
        type Publisher = ::embassy_sync::watch::Sender<
            'static,
            ::rmk::RawMutex,
            SleepStateEvent,
            { 4 },
        >;
        const PUBLISH_IS_NOOP: bool = false;
        fn publisher() -> Self::Publisher {
            SLEEP_STATE_EVENT_EVENT_WATCH.sender()
        }
    }
    impl ::rmk::event::SubscribableEvent for SleepStateEvent {
        type Subscriber = ::embassy_sync::watch::Receiver<
            'static,
            ::rmk::RawMutex,
            SleepStateEvent,
            { 4 },
        >;
        fn subscriber() -> Self::Subscriber {
            let mut receiver = SLEEP_STATE_EVENT_EVENT_WATCH
                .receiver()
                .expect(
                    "Failed to create subscriber for SleepStateEvent. The \'subs\' limit has been exceeded. Increase \'subs\' for this event in keyboard.toml [event] (or #[event(state, subs = N)] for custom state events).",
                );
            let _ = receiver.try_get();
            receiver
        }
    }
    impl ::rmk::event::AsyncPublishableEvent for SleepStateEvent {
        type AsyncPublisher = ::embassy_sync::watch::Sender<
            'static,
            ::rmk::RawMutex,
            SleepStateEvent,
            { 4 },
        >;
        fn publisher_async() -> Result<
            Self::AsyncPublisher,
            ::embassy_sync::pubsub::Error,
        > {
            Ok(SLEEP_STATE_EVENT_EVENT_WATCH.sender())
        }
    }
    impl ::rmk::event::StateEvent for SleepStateEvent {
        fn current() -> Self {
            SLEEP_STATE_EVENT_EVENT_WATCH.try_get().unwrap_or_default()
        }
    }
}
