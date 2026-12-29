//! USB and Rynk share a single download session. The flash task handles
//! local commands and each split manager handles its own forwarded commands.
//! Write reports the next accepted offset. Finish drains the buffers and commits the image.

pub(crate) mod session;

use core::cell::Cell;

use embassy_boot::FirmwareState;
pub use embassy_embedded_hal::flash::partition::Partition;
#[cfg(feature = "dfu_lock")]
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::Mutex;
use embedded_storage_async::nor_flash::NorFlash;
use rmk_types::dfu::DfuStatus;

use crate::core_traits::Runnable;
pub use crate::event::BLOCK_SIZE_DFU;
use crate::event::{DfuCmd, DfuCmdEvent, DfuStatusEvent, DfuTarget, SubscribableEvent, publish_event};

/// Total flash size passed to the embassy-rp Flash const generic.
///
/// Set to 16 MB (the maximum common RP2040 flash size) so that the same
/// binary works on boards with 2, 4, 8 or 16 MB flash.  `new_blocking()`
/// ignores this value at runtime — it is only used for software bounds
/// checking inside embassy-rp.  Because all flash access goes through
/// `Partition` (which has its own partition-sized bounds checks),
/// overshooting the const generic is safe.
#[cfg(feature = "dfu_rp")]
pub const FLASH_SIZE: usize = 16 * 1024 * 1024;

/// Partition layout read from the DFU symbols in `memory.x`.
/// The offsets are flash-relative and come from the `__bootloader_*` symbols
/// that rmk-boot's generated `memory.x` provides.
#[derive(Clone, Copy, Debug)]
pub struct DfuFlashLayout {
    /// Offset of the DFU download partition.
    pub dfu_offset: u32,
    /// Size of the DFU download partition.
    pub dfu_size: u32,
    /// Offset of the boot state partition (holds the embassy-boot state flags).
    pub state_offset: u32,
    /// Size of the boot state partition.
    pub state_size: u32,
    /// Offset of the storage partition.
    pub storage_offset: u32,
    /// Size of the storage partition.
    pub storage_size: u32,
}

/// Read the partition layout from the DFU symbols in `memory.x`.
///
/// # Safety
///
/// Reads linker-defined absolute symbols. The symbols must be present in the
/// linked binary or the firmware will not link.
pub fn dfu_flash_layout() -> DfuFlashLayout {
    unsafe extern "C" {
        static __bootloader_state_start: u8;
        static __bootloader_state_end: u8;
        static __bootloader_dfu_start: u8;
        static __bootloader_dfu_end: u8;
        static __bootloader_storage_start: u8;
        static __bootloader_storage_end: u8;
    }
    // SAFETY: linker-defined symbols — reading their addresses is safe.
    DfuFlashLayout {
        dfu_offset: core::ptr::addr_of!(__bootloader_dfu_start) as usize as u32,
        dfu_size: core::ptr::addr_of!(__bootloader_dfu_end) as usize as u32
            - core::ptr::addr_of!(__bootloader_dfu_start) as usize as u32,
        state_offset: core::ptr::addr_of!(__bootloader_state_start) as usize as u32,
        state_size: core::ptr::addr_of!(__bootloader_state_end) as usize as u32
            - core::ptr::addr_of!(__bootloader_state_start) as usize as u32,
        storage_offset: core::ptr::addr_of!(__bootloader_storage_start) as usize as u32,
        storage_size: core::ptr::addr_of!(__bootloader_storage_end) as usize as u32
            - core::ptr::addr_of!(__bootloader_storage_start) as usize as u32,
    }
}

/// Mutex guarding the flash, shared by all partitions.
pub type FlashMutex<F> = embassy_sync::mutex::Mutex<crate::RawMutex, F>;

/// Build the storage, boot state and DFU download partitions from the
/// `memory.x` layout (see [`dfu_flash_layout`]).
///
/// Returns `(storage, state, dfu)` partitions over the same flash mutex.
/// `storage` is async — pass it straight to the keymap/storage layer.
/// `state` feeds [`mark_booted`]; `dfu` and `state` go into
/// [`FlashDfuHandler::new`].
///
/// When the DFU download partition lives on an external flash (`dfu_ext`),
/// discard the returned `dfu` partition and build the external one yourself.
pub fn partitions_from_linkerscript<'a, F: NorFlash>(
    flash_mutex: &'a FlashMutex<F>,
) -> (
    Partition<'a, crate::RawMutex, F>,
    Partition<'a, crate::RawMutex, F>,
    Partition<'a, crate::RawMutex, F>,
) {
    let layout = dfu_flash_layout();
    let storage = Partition::new(flash_mutex, layout.storage_offset, layout.storage_size);
    let state = Partition::new(flash_mutex, layout.state_offset, layout.state_size);
    let dfu = Partition::new(flash_mutex, layout.dfu_offset, layout.dfu_size);
    (storage, state, dfu)
}

/// Mark firmware boot as successful so the bootloader doesn't revert the
/// update on the next reset.
///
/// `state` is the boot state partition — typically built with
/// [`partitions_from_linkerscript`].
///
/// Must be called *after* the firmware is confirmed running.
///
/// When using [`FlashDfuHandler`], this is called automatically — but users
/// need this free function if they use a swap-based bootloader outside of RMK
/// and don't have a `FlashDfuHandler`.
pub async fn mark_booted<STATE: NorFlash>(state: &mut STATE) {
    if state.confirm().await.is_err() {
        error!("dfu: mark_booted failed — firmware may revert on next reset");
    }
}

#[cfg(feature = "dfu_split")]
mod split;
#[cfg(feature = "dfu_split")]
pub use self::split::{get_firmware_update_data, set_firmware_update_data};
mod hash;
pub use self::hash::read_embedded_firmware_hash;

/// Consume one physical grant at Start, even if the download is later cancelled.
pub(crate) fn dfu_lock_check() -> Result<(), ()> {
    #[cfg(feature = "dfu_lock")]
    if DFU_LOCKED.lock(|locked| locked.replace(true)) {
        publish_event(DfuCmdEvent(DfuCmd::UnlockRequest, 0));
        return Err(());
    }
    Ok(())
}

/// Board bootloader operations. The transport and download partition are shared
/// across bootloaders. An embassy-boot state partition implements this directly.
#[allow(async_fn_in_trait)]
pub trait DfuBoot {
    /// CRC32 of the running application, using the same bytes as the update file.
    fn running_crc(&self) -> u32;

    /// Confirm the current boot so a subsequent reset keeps this image.
    async fn confirm(&mut self) -> Result<(), ()>;

    /// Validate the downloaded image and select it for the next boot.
    /// Return an error without switching slots if the image is unsuitable.
    async fn activate(&mut self, header: [u8; 8], len: u32) -> Result<(), ()>;

    /// Some bootloaders reserve scratch space in the download slot.
    fn max_image_len(&self) -> u32 {
        u32::MAX
    }
}

impl<S: NorFlash> DfuBoot for S {
    fn running_crc(&self) -> u32 {
        read_embedded_firmware_hash()
    }

    async fn confirm(&mut self) -> Result<(), ()> {
        let mut aligned = [0u8; 16];
        FirmwareState::new(self, &mut aligned[..S::WRITE_SIZE])
            .mark_booted()
            .await
            .map_err(|_| ())
    }

    async fn activate(&mut self, hdr: [u8; 8], len: u32) -> Result<(), ()> {
        #[cfg(not(target_os = "none"))]
        let _ = len;
        let msp = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let reset = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        #[cfg(target_os = "none")]
        {
            unsafe extern "C" {
                static __vector_table: u8;
            }
            let start = core::ptr::addr_of!(__vector_table) as u32;
            if reset.wrapping_sub(start) >= len {
                return Err(());
            }
        }
        if msp == 0 || msp == 0xFFFF_FFFF || reset & 1 == 0 || reset == 0xFFFF_FFFF {
            error!("dfu: sanity check failed (msp={:#010x}, reset={:#010x})", msp, reset);
            return Err(());
        }
        let mut aligned = [0u8; 16];
        FirmwareState::new(self, &mut aligned[..S::WRITE_SIZE])
            .mark_updated()
            .await
            .map_err(|_| ())
    }

    fn max_image_len(&self) -> u32 {
        #[cfg(target_os = "none")]
        {
            unsafe extern "C" {
                static __bootloader_active_start: u8;
                static __bootloader_active_end: u8;
            }
            core::ptr::addr_of!(__bootloader_active_end) as u32 - core::ptr::addr_of!(__bootloader_active_start) as u32
        }
        #[cfg(not(target_os = "none"))]
        {
            u32::MAX
        }
    }
}

// A split peripheral also announces its running CRC before any host request.
static IMAGE: Mutex<crate::RawMutex, Cell<(u32, u32)>> = Mutex::new(Cell::new((0, 0)));

pub(crate) fn image_capacity() -> u32 {
    IMAGE.lock(|image| image.get().0)
}

#[cfg(any(feature = "rynk", feature = "dfu_split"))]
pub(crate) fn running_crc() -> u32 {
    IMAGE.lock(|image| image.get().1)
}

/// Flash-side DFU updater.
///
/// Owns the download and state partitions. Run it alongside the transports.
/// Build the partitions with [`partitions_from_linkerscript`].
pub struct FlashDfuHandler<DFU: NorFlash + Clone, STATE: DfuBoot> {
    dfu_partition: DFU,
    state_partition: STATE,
    last_erased_page: Option<u32>,
    written_len: u32,
}

impl<DFU: NorFlash + Clone, STATE: DfuBoot> FlashDfuHandler<DFU, STATE> {
    /// Build the DFU updater from a DFU download partition and a boot state
    /// partition.
    pub fn new(dfu_partition: DFU, state_partition: STATE) -> Self {
        let capacity = state_partition.max_image_len().min(dfu_partition.capacity() as u32);
        let crc = state_partition.running_crc();
        IMAGE.lock(|image| image.set((capacity, crc)));
        Self {
            dfu_partition,
            state_partition,
            last_erased_page: None,
            written_len: 0,
        }
    }

    /// Write a chunk of firmware data at the given partition offset.
    ///
    /// Pages are erased on demand — only the first time a particular page
    /// is encountered. This avoids a long blocking erase of the entire
    /// DFU partition on the very first chunk.
    pub async fn write_chunk(&mut self, offset: u32, data: &[u8]) -> Result<(), ()> {
        let dfu = &mut self.dfu_partition;
        if data.is_empty() {
            return Ok(());
        }
        let write_size = DFU::WRITE_SIZE as u32;
        let tail = data.len() % DFU::WRITE_SIZE;
        if !offset.is_multiple_of(write_size) || (tail != 0 && DFU::WRITE_SIZE > 16) {
            error!(
                "dfu: unaligned write — offset={}, len={}, write_size={}",
                offset,
                data.len(),
                write_size
            );
            return Err(());
        }
        let erase_size = DFU::ERASE_SIZE as u32;
        let end = offset + data.len() as u32;
        for page in offset / erase_size..=(end - 1) / erase_size {
            if self.last_erased_page != Some(page) {
                dfu.erase(page * erase_size, (page + 1) * erase_size)
                    .await
                    .map_err(|_| ())?;
                self.last_erased_page = Some(page);
            }
        }
        let (whole, tail) = data.split_at(data.len() - tail);
        if !whole.is_empty() {
            dfu.write(offset, whole).await.map_err(|_| ())?;
        }
        // Padding a partial flash line must not change the reported length or CRC.
        if !tail.is_empty() {
            let mut line = [0xff; 16];
            line[..tail.len()].copy_from_slice(tail);
            dfu.write(offset + whole.len() as u32, &line[..DFU::WRITE_SIZE])
                .await
                .map_err(|_| ())?;
        }
        self.written_len = self.written_len.max(end);
        publish_event(DfuStatusEvent::new(DfuStatus::Downloading));
        Ok(())
    }

    /// Read back the entire DFU partition and compute its CRC-32.
    ///
    /// Only the bytes up to the highest written offset are included.
    pub async fn compute_dfu_crc(&self) -> Result<u32, ()> {
        let mut dfu = self.dfu_partition.clone();
        let len = self.written_len as usize;
        let mut crc = crate::crc32::Crc32::new();
        let mut buf = [0u8; 256];
        let mut pos = 0u32;
        while (pos as usize) < len {
            let chunk_len = core::cmp::min(256, len - pos as usize);
            dfu.read(pos, &mut buf[..chunk_len]).await.map_err(|_| ())?;
            crc.update(&buf[..chunk_len]);
            pos += chunk_len as u32;
        }
        Ok(crc.finalize())
    }

    /// Mark the new firmware as valid and reset into it.
    ///
    /// The boot backend validates and selects the image before reset.
    pub async fn mark_updated_and_reset(&mut self) -> Result<(), ()> {
        self.mark_updated().await?;
        crate::boot::reboot_keyboard();
        Ok(())
    }

    async fn mark_updated(&mut self) -> Result<(), ()> {
        let mut header = [0; 8];
        self.dfu_partition.read(0, &mut header).await.map_err(|_| ())?;
        self.state_partition.activate(header, self.written_len).await?;
        publish_event(DfuStatusEvent::new(DfuStatus::Finished));
        Ok(())
    }

    /// Mark firmware boot as successful so the bootloader doesn't revert the
    /// update on the next reset.
    ///
    /// Called when the flash task starts on either half.
    pub async fn mark_booted(&mut self) {
        if self.state_partition.confirm().await.is_err() {
            error!("dfu: failed to confirm the running image");
        }
    }
}

impl<DFU: NorFlash + Clone, STATE: DfuBoot> Runnable for FlashDfuHandler<DFU, STATE> {
    async fn run(&mut self) -> ! {
        let mut sub = DfuCmdEvent::subscriber();
        self.mark_booted().await;
        // Two buffers let the transport fill one while flash drains the other.
        const BATCH: usize = 7 * BLOCK_SIZE_DFU;
        let mut filling = &mut heapless::Vec::<u8, BATCH>::new();
        let mut writing = &mut heapless::Vec::<u8, BATCH>::new();
        let mut accepted = 0;
        loop {
            let receive = async {
                loop {
                    let event = sub.next_message_pure().await;
                    if !event.current() || !matches!(event.0.target(), Some(DfuTarget::Central | DfuTarget::Local)) {
                        continue;
                    }
                    let DfuCmd::Write(_, offset, data) = &event.0 else {
                        break (event, false);
                    };
                    if *offset != accepted
                        || data.is_empty()
                        || offset
                            .checked_add(data.len() as u32)
                            .is_none_or(|end| end > image_capacity())
                    {
                        event.complete(Err(()));
                        continue;
                    }
                    filling.extend_from_slice(data).unwrap();
                    accepted += data.len() as u32;
                    // The first write and partial flash lines need an immediate result.
                    let flush = *offset == 0 || data.len() < 16 || !data.len().is_multiple_of(DFU::WRITE_SIZE);
                    if flush || filling.capacity() - filling.len() < BLOCK_SIZE_DFU {
                        break (event, !flush);
                    }
                    event.complete(Ok(accepted));
                }
            };
            let ((event, queue_batch), previous) =
                embassy_futures::join::join(receive, self.write_chunk(self.written_len, writing)).await;
            writing.clear();
            if matches!(event.0, DfuCmd::Start(_)) {
                filling.clear();
                self.written_len = 0;
                self.last_erased_page = None;
                accepted = 0;
                continue;
            }
            #[cfg(feature = "rynk")]
            if matches!(event.0, DfuCmd::Hash(_)) {
                filling.clear();
                event.complete(Ok(running_crc()));
                continue;
            }
            if previous.is_err() || !event.current() {
                filling.clear();
                event.complete(Err(()));
                continue;
            }
            if queue_batch {
                core::mem::swap(&mut filling, &mut writing);
                event.complete(Ok(accepted));
                continue;
            }
            let flushed = self.write_chunk(self.written_len, filling).await;
            filling.clear();
            let result = match &event.0 {
                _ if flushed.is_err() => Err(()),
                DfuCmd::Write(..) => Ok(self.written_len),
                #[cfg(feature = "dfu_split")]
                DfuCmd::ComputeCrc => self.compute_dfu_crc().await,
                DfuCmd::Finish(_, expected) => {
                    if self.written_len < 8 || (expected.is_some() && self.compute_dfu_crc().await.ok() != *expected) {
                        Err(())
                    } else {
                        self.mark_updated().await.map(|_| self.written_len)
                    }
                }
                _ => unreachable!(),
            };
            event.complete(result);
            if let DfuCmd::Finish(target, expected) = event.0
                && result.is_ok()
            {
                // dfu-util 0.11 waits an extra second after dfuMANIFEST.
                // Keep local USB alive for its final GETSTATUS and optional reset.
                let delay = match (target, expected) {
                    (DfuTarget::Central, None) => 2000,
                    _ => 300,
                };
                embassy_time::Timer::after_millis(delay).await;
                crate::boot::reboot_keyboard();
            }
        }
    }
}

/// `true` while DFU is locked (default). Cleared by `DfuLock` when unlock keys are pressed.
#[cfg(feature = "dfu_lock")]
static DFU_LOCKED: Mutex<crate::RawMutex, Cell<bool>> = Mutex::new(Cell::new(true));

/// Physical-key gate that prevents accidental or unauthorised DFU downloads.
///
/// When enabled via the `dfu_lock` feature, every DFU download attempt
/// (central or peripheral passthrough) first triggers a
/// [`DfuCmd::UnlockRequest`](crate::dfu::DfuCmd::UnlockRequest) event.
/// [`DfuLock`] picks up that event, opens a 10 s unlock window, and polls
/// the matrix at 50 ms intervals looking for the key combination configured
/// in `unlock_keys`.  Once all listed keys are pressed simultaneously the
/// global [`DFU_LOCKED`] flag is cleared and another 10 s countdown starts —
/// the host must start one download within that window. Starting consumes
/// the grant even when the host later cancels the download.
///
/// # Example
///
/// ```ignore
/// let mut dfu_lock = DfuLock::new(&[(0, 0), (1, 1)], &keymap);
/// // in run_all!:
/// dfu_lock,
/// ```
#[cfg(feature = "dfu_lock")]
pub struct DfuLock<'a> {
    unlock_keys: &'a [(u8, u8)],
    keymap: &'a crate::keymap::KeyMap<'a>,
}

#[cfg(feature = "dfu_lock")]
impl<'a> DfuLock<'a> {
    /// Create a new DFU lock.
    ///
    /// `unlock_keys` lists matrix positions `(row, col)` that must all be
    /// held down simultaneously to unlock DFU.  `keymap` is used to read
    /// the physical matrix state.
    pub fn new(unlock_keys: &'a [(u8, u8)], keymap: &'a crate::keymap::KeyMap<'a>) -> Self {
        Self { unlock_keys, keymap }
    }
}

#[cfg(feature = "dfu_lock")]
impl<'a> Runnable for DfuLock<'a> {
    async fn run(&mut self) -> ! {
        use embassy_time::{Duration, Instant, Timer};

        let mut sub = DfuCmdEvent::subscriber();
        let mut deadline = None;
        loop {
            let event = if let Some(at) = deadline {
                match select(sub.next_message_pure(), Timer::at(at)).await {
                    Either::First(event) => event,
                    Either::Second(_) => {
                        DFU_LOCKED.lock(|locked| locked.set(true));
                        publish_event(DfuStatusEvent::new(DfuStatus::Idle));
                        deadline = None;
                        continue;
                    }
                }
            } else {
                sub.next_message_pure().await
            };
            match event.0 {
                DfuCmd::UnlockRequest => {}
                DfuCmd::Start(_) | DfuCmd::Write(..) => {
                    deadline = Some(Instant::now() + Duration::from_secs(30));
                    continue;
                }
                DfuCmd::Finish(..) => {
                    deadline = None;
                    continue;
                }
                #[cfg(any(feature = "rynk", feature = "dfu_split"))]
                _ => continue,
            }

            info!("dfu_lock: DFU activity detected, unlock window open for 10 s");
            info!("dfu_lock: waiting for unlock keys");
            publish_event(DfuStatusEvent::new(DfuStatus::LockWaiting));

            let until = Instant::now() + Duration::from_secs(10);
            loop {
                if self
                    .unlock_keys
                    .iter()
                    .all(|(row, col)| self.keymap.read_matrix_key(*row, *col))
                {
                    DFU_LOCKED.lock(|locked| locked.set(false));
                    deadline = Some(Instant::now() + Duration::from_secs(10));
                    publish_event(DfuStatusEvent::new(DfuStatus::LockUnlocked));
                    break;
                }
                if Instant::now() >= until {
                    deadline = None;
                    publish_event(DfuStatusEvent::new(DfuStatus::Idle));
                    break;
                }
                Timer::after_millis(50).await;
            }
        }
    }
}

#[cfg(all(test, feature = "dfu_lock"))]
#[test]
fn a_cancelled_download_does_not_authorize_the_next_one() {
    use embassy_time::Timer;
    use rmk_types::action::KeyAction;

    use crate::config::{BehaviorConfig, PositionalConfig};
    use crate::event::KeyboardEvent;
    use crate::keymap::{KeyMap, KeymapData};
    use crate::test_support::test_block_on;

    test_block_on(async {
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let mut data = KeymapData::<1, 1, 1, 0>::new([[[KeyAction::No]]]);
        let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
        let mut gate = DfuLock::new(&[(0, 0)], &keymap);
        let script = async {
            for _ in 0..2 {
                assert!(
                    dfu_lock_check().is_err(),
                    "a new transfer needs its own physical unlock"
                );
                keymap.update_matrix_state(&KeyboardEvent::key(0, 0, true));
                Timer::after_millis(100).await;
                keymap.update_matrix_state(&KeyboardEvent::key(0, 0, false));
                let session = session::Session::claim().unwrap();
                assert!(dfu_lock_check().is_ok());
                session.start(DfuTarget::Central);
                Timer::after_millis(1).await;
                drop(session);
            }
        };
        select(gate.run(), script).await;
    });
}

#[cfg(all(test, feature = "storage", feature = "rynk"))]
#[test]
fn buffered_download_drains_before_activation_and_discards_cancelled_data() {
    use core::cell::Cell;

    use embassy_futures::select::select;

    use crate::test_support::{InMemoryFlash, test_block_on};

    struct Boot<'a>(&'a Cell<u32>);
    impl DfuBoot for Boot<'_> {
        fn running_crc(&self) -> u32 {
            123
        }
        async fn confirm(&mut self) -> Result<(), ()> {
            Ok(())
        }
        async fn activate(&mut self, header: [u8; 8], len: u32) -> Result<(), ()> {
            assert_eq!(header, [7; 8]);
            self.0.set(len);
            Ok(())
        }
    }

    test_block_on(async {
        let flash = InMemoryFlash::<12288, 4096, 16>::new();
        let mutex = FlashMutex::new(crate::storage::async_flash_wrapper(flash.clone()));
        let activated = Cell::new(0);
        let mut handler = FlashDfuHandler::new(Partition::new(&mutex, 0, 12288), Boot(&activated));
        let target = DfuTarget::Central;
        let block = |offset, data: &[u8]| DfuCmd::Write(target, offset, heapless::Vec::from_slice(data).unwrap());
        let script = async {
            {
                let session = session::Session::claim().unwrap();
                assert_eq!(session.request(DfuCmd::Hash(target)).await, Ok(123));
                session.start(target);
                session.request(block(0, &[1; 224])).await.unwrap();
                session.request(block(224, &[2; 224])).await.unwrap();
            }
            let image = [7; 9048];
            let crc = crate::crc32::crc32(&image);
            for fail in [true, false] {
                let start = flash.writes();
                let session = session::Session::claim().unwrap();
                session.start(target);
                for (i, data) in image.chunks(224).enumerate() {
                    let offset = i as u32 * 224;
                    let result = session.request(block(offset, data)).await;
                    if fail && result.is_err() {
                        assert_eq!(activated.get(), 0);
                        break;
                    }
                    assert_eq!(result, Ok(offset + data.len() as u32));
                    if fail {
                        flash.fail_writes(true);
                    }
                }
                if fail {
                    flash.fail_writes(false);
                    assert_eq!(flash.writes(), start + 1);
                } else {
                    assert_eq!(session.request(DfuCmd::Finish(target, Some(crc))).await, Ok(9048));
                    assert_eq!(activated.get(), 9048);
                    assert!(flash.writes() - start < 10);
                }
            }
        };
        select(handler.run(), script).await;
    });
}
