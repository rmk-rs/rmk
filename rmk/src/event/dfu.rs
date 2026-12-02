//! DFU events

use rmk_macro::event;
use rmk_types::dfu::DfuStatus;

/// Block size of a DFU download transferred per USB control request.
/// Larger values speed up firmware downloads. Must match the USB control
/// buffer size used by the host.
pub const BLOCK_SIZE_DFU: usize = 512;

/// Max DFU alternate settings on a single DFU interface.
/// Alt 0 is always the central; the remaining slots are split peripherals.
pub(crate) const MAX_DFU_ALTS: usize = crate::NUM_SPLIT_PERIPHERALS + 1;

/// Identifies the target of a DFU command — local central firmware or a
/// specific split peripheral.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum DfuTarget {
    Central,
    /// Commands from the split peripheral to its own FlashDfuHandler.
    /// Only used on the peripheral side — the central never publishes this target.
    Local,
    ForwardPeripheral(u8),
}

/// A DFU step, published as a `DfuCmdEvent`. The target picks the handler:
///
/// - `Central`: the central's `FlashDfuHandler` writes its own flash.
/// - `ForwardPeripheral(n)`: `PeripheralManager` forwards it to peripheral `n`.
/// - `Local`: a peripheral's own `FlashDfuHandler` writes its flash.
///
/// The USB DFU proxy (`usb/dfu.rs`) publishes `Central` and `ForwardPeripheral` commands.
/// `run_rmk_split_peripheral` publishes `Local` commands and `ComputeCrc`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum DfuCmd {
    Start(DfuTarget),
    /// `Write(target, offset, data)` — offset is the flash byte offset.
    Write(DfuTarget, u32, heapless::Vec<u8, { BLOCK_SIZE_DFU }>),
    Finish(DfuTarget),
    SystemReset(DfuTarget),
    /// Wake-up signal from `dfu_lock_check()` to the `DfuLock` unlock state machine.
    UnlockRequest,
    /// Peripheral requests end-to-end CRC verification (no target).
    #[cfg(feature = "dfu_split")]
    ComputeCrc,
}

impl DfuCmd {
    /// The target (central or peripheral) of this command, if applicable.
    pub(crate) fn target(&self) -> Option<DfuTarget> {
        match self {
            DfuCmd::Start(t) | DfuCmd::Write(t, _, _) | DfuCmd::Finish(t) | DfuCmd::SystemReset(t) => Some(*t),
            DfuCmd::UnlockRequest => None,
            #[cfg(feature = "dfu_split")]
            DfuCmd::ComputeCrc => None,
        }
    }

    /// Returns `true` when this command is for the central flash updater.
    pub(crate) fn is_central(&self) -> bool {
        matches!(self.target(), Some(DfuTarget::Central))
    }

    /// Returns `true` when this command targets a known peripheral (valid id range).
    pub(crate) fn is_valid_peripheral(&self) -> bool {
        matches!(self.target(), Some(DfuTarget::ForwardPeripheral(id)) if (id as usize) < MAX_DFU_ALTS)
    }
}

/// DFU status changed event
#[event(
    channel_size = crate::DFU_STATUS_EVENT_CHANNEL_SIZE,
    pubs = crate::DFU_STATUS_EVENT_PUB_SIZE,
    subs = crate::DFU_STATUS_EVENT_SUB_SIZE
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DfuStatusEvent(pub DfuStatus);

impl DfuStatusEvent {
    pub fn new(status: DfuStatus) -> Self {
        Self(status)
    }
}

impl_payload_wrapper!(DfuStatusEvent, DfuStatus);

/// DFU command event — published by the USB proxy (ISR context) and consumed
/// by [`FlashDfuHandler`](crate::dfu::FlashDfuHandler) (central) and
/// `PeripheralManager` (peripheral passthrough).
#[event(
    channel_size = crate::DFU_CMD_EVENT_CHANNEL_SIZE,
    pubs = crate::DFU_CMD_EVENT_PUB_SIZE,
    subs = crate::DFU_CMD_EVENT_SUB_SIZE
)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DfuCmdEvent(pub(crate) DfuCmd);
