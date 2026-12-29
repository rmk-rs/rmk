use core::cell::Cell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant};
use rmk_types::dfu::DfuStatus;

use crate::event::{DfuCmd, DfuCmdEvent, DfuStatusEvent, DfuTarget, publish_event};

// A single writer owns the download slot. Ignore completions from a dropped
// link after a new writer has claimed the slot.
static OWNER: Mutex<crate::RawMutex, Cell<(u32, Option<Instant>)>> = Mutex::new(Cell::new((0, None)));
static REPLY: Signal<crate::RawMutex, Result<u32, ()>> = Signal::new();
const IDLE: Duration = Duration::from_secs(30);

fn is_current(generation: u32) -> bool {
    let (id, last) = OWNER.lock(|owner| owner.get());
    id == generation && last.is_some_and(|t| t.elapsed() < IDLE)
}

pub(crate) struct Session(u32);

impl Session {
    pub(crate) fn claim() -> Result<Self, ()> {
        OWNER.lock(|owner| {
            let (id, last) = owner.get();
            if last.is_some_and(|t| t.elapsed() < IDLE) {
                return Err(());
            }
            let id = id.wrapping_add(1);
            owner.set((id, Some(Instant::now())));
            Ok(Self(id))
        })
    }

    pub(crate) fn start(&self, target: DfuTarget) {
        publish_event(DfuCmdEvent(DfuCmd::Start(target), self.0));
        publish_event(DfuStatusEvent::new(DfuStatus::Started));
    }

    pub(crate) fn submit(&self, cmd: DfuCmd) -> Result<(), ()> {
        let event = DfuCmdEvent(cmd, self.0);
        if !event.current() {
            return Err(());
        }
        OWNER.lock(|owner| owner.set((self.0, Some(Instant::now()))));
        REPLY.reset();
        publish_event(event);
        Ok(())
    }

    #[cfg(any(feature = "dfu_split", feature = "rynk"))]
    pub(crate) async fn request(&self, cmd: DfuCmd) -> Result<u32, ()> {
        self.submit(cmd)?;
        embassy_time::with_timeout(Duration::from_secs(20), REPLY.wait())
            .await
            .map_err(|_| ())?
    }

    #[cfg(not(feature = "_no_usb"))]
    pub(crate) fn poll(&self) -> Option<Result<u32, ()>> {
        if !is_current(self.0) {
            return Some(Err(()));
        }
        REPLY.try_take()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        OWNER.lock(|owner| {
            if owner.get().0 == self.0 {
                owner.set((self.0, None));
            }
        });
    }
}

impl DfuCmdEvent {
    pub(crate) fn current(&self) -> bool {
        is_current(self.1)
    }

    pub(crate) fn complete(&self, result: Result<u32, ()>) {
        if self.current() {
            if result.is_err() {
                publish_event(DfuStatusEvent::new(DfuStatus::Error));
            }
            REPLY.signal(result);
        }
    }
}
