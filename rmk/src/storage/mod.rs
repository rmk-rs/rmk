pub(crate) mod schema;

use core::future::{Future, poll_fn};

use embassy_embedded_hal::adapter::BlockingAsync;
use embassy_sync::channel::{Channel, TrySendError};
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embedded_storage::nor_flash::{NorFlash, NorFlashError, NorFlashErrorKind};
use embedded_storage_async::nor_flash::NorFlash as AsyncNorFlash;
use postcard::experimental::max_size::MaxSize;
pub use schema::USER_DATA_MAX_SIZE;
use schema::{EntryKey, MAX_VALUE_SIZE, SCHEMA_HASH, StorageKey};
use sequential_storage::Error as SSError;
#[cfg(not(feature = "host"))]
use sequential_storage::cache::Uncached;
#[cfg(feature = "host")]
use sequential_storage::cache::key_pointers::ArrayKeyPointers;
#[cfg(feature = "host")]
use sequential_storage::cache::page_pointers::ArrayPagePointers;
#[cfg(feature = "host")]
use sequential_storage::cache::page_states::CalculatedPageStates;
use sequential_storage::cache::{Cache, CacheImpl};
use sequential_storage::map::{MapConfig, MapStorage, SerializationError};

use crate::boot::reboot_keyboard;
use crate::config::StorageConfig;

/// Holds any one item with its key and framing; a multiple of 32 because
/// `sequential-storage` wants that alignment on some flashes.
const BUFFER_SIZE: usize = (StorageKey::POSTCARD_MAX_SIZE + MAX_VALUE_SIZE).next_multiple_of(32);
const _: () = core::assert!(StorageKey::POSTCARD_MAX_SIZE + MAX_VALUE_SIZE <= u16::MAX as usize);

/// Compact byte buffer for encoded storage values.
#[derive(Debug)]
struct StoredBytes {
    len: u16,
    buf: [u8; MAX_VALUE_SIZE],
}

impl StoredBytes {
    fn encode<V: serde::Serialize>(value: &V) -> Option<Self> {
        let mut out = Self {
            len: 0,
            buf: [0; MAX_VALUE_SIZE],
        };
        out.len = postcard::to_slice(value, &mut out.buf).ok()?.len() as u16;
        Some(out)
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        &self.buf[..usize::from(self.len).min(MAX_VALUE_SIZE)]
    }

    fn from_slice(src: &[u8]) -> Option<Self> {
        let mut buf = [0; MAX_VALUE_SIZE];
        buf.get_mut(..src.len())?.copy_from_slice(src);
        Some(Self {
            len: src.len() as u16,
            buf,
        })
    }
}

/// An operation request to the `Storage` task.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum FlashOperationMessage {
    /// Save postcard-encoded bytes under `StorageKey`.
    Store(StorageKey, StoredBytes),
    /// Read raw postcard-encoded bytes by [`StorageKey`].
    Read(StorageKey),
    /// Fully erase and reset the storage.
    Reset,
}

// Requests to the storage task, handled in order (FIFO). Each carries the id `REPLY` answers it
// under, `None` when nobody waits. Send through `store`/`store_unchecked`/`read`/`reset`.
static FLASH_CHANNEL: Channel<crate::RawMutex, (FlashOperationMessage, Option<u8>), { crate::FLASH_CHANNEL_SIZE }> =
    Channel::new();
/// The in-flight request's id: the lock hands it out and holds it until the reply arrives,
/// so only one request waits on `REPLY` at a time.
static REQUEST_ID: Mutex<crate::RawMutex, u8> = Mutex::new(0);
/// Storage's reply of a request, `(request id, reply)`.
static REPLY: Signal<crate::RawMutex, (u8, Result<Option<StoredBytes>, ()>)> = Signal::new();

#[cold]
#[inline(never)]
fn log_decode_error(key: StorageKey) {
    error!("Failed to decode {:?}", key);
}

#[inline(never)]
fn into_store_message(key: StorageKey, encoded: Option<StoredBytes>) -> Option<FlashOperationMessage> {
    match encoded {
        Some(bytes) => Some(FlashOperationMessage::Store(key, bytes)),
        None => {
            error!("Failed to encode {:?}", key);
            None
        }
    }
}

/// Poll-send `message` onto `FLASH_CHANNEL` without duplicating it in an inner send future.
fn poll_send(
    message: &mut Option<FlashOperationMessage>,
    reply_id: Option<u8>,
    cx: &mut core::task::Context<'_>,
) -> core::task::Poll<()> {
    loop {
        let Some(msg) = message.take() else {
            return core::task::Poll::Ready(());
        };
        match FLASH_CHANNEL.try_send((msg, reply_id)) {
            Ok(()) => return core::task::Poll::Ready(()),
            Err(TrySendError::Full((rejected, _))) => {
                *message = Some(rejected);
                if FLASH_CHANNEL.poll_ready_to_send(cx).is_pending() {
                    return core::task::Poll::Pending;
                }
            }
        }
    }
}

/// Send `message` to the storage task and wait for its reply.
/// Not an `async fn`, and no `send` future: either would hold a second copy of `message`.
#[allow(clippy::manual_async_fn)]
fn request(mut message: Option<FlashOperationMessage>) -> impl Future<Output = Result<Option<StoredBytes>, ()>> {
    async move {
        if message.is_none() {
            return Err(());
        }
        let mut id = REQUEST_ID.lock().await;
        *id = id.wrapping_add(1);
        poll_fn(|cx| poll_send(&mut message, Some(*id), cx)).await;
        // A predecessor cancelled after sending leaves its reply in the slot first: skip it by id.
        loop {
            let (replied, reply) = REPLY.wait().await;
            if replied == *id {
                return reply;
            }
        }
    }
}

fn send_unchecked(mut message: Option<FlashOperationMessage>) -> impl Future<Output = ()> {
    poll_fn(move |cx| poll_send(&mut message, None, cx))
}

/// Drops a write reply's unused `Option<StoredBytes>` without a second coroutine frame or panic string.
struct IgnoreReply<F>(F);

impl<F: Future<Output = Result<Option<StoredBytes>, ()>>> Future for IgnoreReply<F> {
    type Output = Result<(), ()>;

    fn poll(self: core::pin::Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> core::task::Poll<Self::Output> {
        // SAFETY: `self.0` is structurally pinned (`IgnoreReply` has no `Drop` or manual `Unpin`).
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.0) };
        inner.poll(cx).map(|r| r.map(|_| ()))
    }
}

/// Write `value` under `key`, resolving once it has landed on flash.
pub(crate) fn store<V: serde::Serialize>(key: EntryKey<V>, value: V) -> impl Future<Output = Result<(), ()>> {
    IgnoreReply(request(into_store_message(key.0, StoredBytes::encode(&value))))
}

/// Write `value` under `key` without waiting for the result.
pub(crate) fn store_unchecked<V: serde::Serialize>(key: EntryKey<V>, value: V) -> impl Future<Output = ()> {
    send_unchecked(into_store_message(key.0, StoredBytes::encode(&value)))
}

/// Read a stored value by its strongly typed [`EntryKey`].
pub(crate) async fn read<V: serde::de::DeserializeOwned>(key: EntryKey<V>) -> Result<Option<V>, ()> {
    let Some(bytes) = request(Some(FlashOperationMessage::Read(key.0))).await? else {
        return Ok(None);
    };
    key.decode(bytes.as_slice())
        .map(Some)
        .map_err(|_| log_decode_error(key.0))
}

/// Erase everything and reboot. Fire and forget.
pub(crate) fn reset() -> impl Future<Output = ()> {
    send_unchecked(Some(FlashOperationMessage::Reset))
}

/// Persist user-defined `bytes` in board-defined slot `slot`. RMK never looks inside one.
///
/// `Err` when `bytes` is longer than [`USER_DATA_MAX_SIZE`].
pub async fn store_user_data(slot: u8, bytes: &[u8]) -> Result<(), heapless::CapacityError> {
    let data = heapless::Vec::from_slice(bytes)?;
    store_unchecked(StorageKey::user_data(slot), data).await;
    Ok(())
}

/// Read back slot `slot`, `None` if nothing was ever stored there.
///
/// Answered by the storage task, so it only works once `Storage` is running.
pub async fn read_user_data(slot: u8) -> Option<heapless::Vec<u8, USER_DATA_MAX_SIZE>> {
    read(StorageKey::user_data(slot)).await.ok().flatten()
}

pub fn async_flash_wrapper<F: NorFlash>(flash: F) -> BlockingAsync<F> {
    embassy_embedded_hal::adapter::BlockingAsync::new(flash)
}

// Without a host configurator (`vial`/`rynk`), storage holds only a handful of system keys,
// so skip sequential-storage's 500+ B page/key cache.
#[cfg(not(feature = "host"))]
type DefaultCache = Cache<Uncached, Uncached, Uncached, StorageKey>;
#[cfg(feature = "host")]
type DefaultCache = Cache<CalculatedPageStates, ArrayPagePointers<32>, ArrayKeyPointers<StorageKey, 32>, StorageKey>;

/// Storage for the firmwares that hold no keymap of their own, a split peripheral and a dongle.
#[cfg(any(feature = "split", feature = "dongle"))]
pub async fn new_storage_without_keymap<F: AsyncNorFlash>(
    flash: F,
    storage_config: StorageConfig,
) -> impl crate::core_traits::Runnable {
    StorageInner::new(flash, &storage_config, Cache::new_uncached).await.0
}

struct StorageInner<F: AsyncNorFlash, C: CacheImpl<StorageKey>> {
    flash: MapStorage<StorageKey, F, C>,
    buffer: [u8; BUFFER_SIZE],
}

impl<F: AsyncNorFlash, C: CacheImpl<StorageKey>> StorageInner<F, C> {
    async fn fetch<V: serde::de::DeserializeOwned>(&mut self, key: EntryKey<V>) -> Result<Option<V>, ()> {
        self.flash
            .fetch_item::<&[u8]>(&mut self.buffer, &key.0)
            .await
            .map_err(print_storage_error)?
            .map(|bytes| key.decode(bytes).map_err(|_| log_decode_error(key.0)))
            .transpose()
    }

    async fn put_raw(&mut self, key: StorageKey, bytes: &[u8]) -> Result<(), SSError<F::Error>> {
        self.flash
            .store_item(&mut self.buffer, &key, &bytes)
            .await
            .inspect_err(|_| error!("Failed to store {:?}", key))
    }

    // Encode before entering the async block so the future holds `StoredBytes` once and stays monomorphized over `F` alone.
    #[allow(clippy::manual_async_fn)]
    fn put_encoded(
        &mut self,
        key: StorageKey,
        encoded: Option<StoredBytes>,
    ) -> impl Future<Output = Result<(), SSError<F::Error>>> {
        async move {
            let bytes = encoded
                .as_ref()
                .ok_or(SSError::SerializationError(SerializationError::BufferTooSmall))?;
            self.put_raw(key, bytes.as_slice()).await
        }
    }

    fn put<V: serde::Serialize>(
        &mut self,
        key: EntryKey<V>,
        value: &V,
    ) -> impl Future<Output = Result<(), SSError<F::Error>>> + use<'_, F, C, V> {
        self.put_encoded(key.0, StoredBytes::encode(value))
    }

    /// Initialize flash storage and return `(storage, schema_matched)`.
    async fn new(flash: F, storage_config: &StorageConfig, make_cache: impl Fn() -> C) -> (Self, bool) {
        assert!(
            storage_config.num_sectors >= 2,
            "Number of used sector for storage must larger than 1"
        );

        // `start_addr == 0` means the last `num_sectors` sectors, except on nRF BLE builds without
        // DFU, which keep the historical 0x6_0000; with DFU rmk-boot places the partition.
        #[cfg(all(feature = "_nrf_ble", not(feature = "_dfu")))]
        let start_addr = if storage_config.start_addr == 0 {
            0x0006_0000
        } else {
            storage_config.start_addr
        };
        #[cfg(not(all(feature = "_nrf_ble", not(feature = "_dfu"))))]
        let start_addr = storage_config.start_addr;

        let storage_range = if start_addr == 0 {
            (flash.capacity() - storage_config.num_sectors as usize * F::ERASE_SIZE) as u32..flash.capacity() as u32
        } else {
            assert!(
                start_addr.is_multiple_of(F::ERASE_SIZE),
                "Storage's start addr MUST BE a multiplier of sector size"
            );
            start_addr as u32..(start_addr + storage_config.num_sectors as usize * F::ERASE_SIZE) as u32
        };
        info!(
            "Flash capacity {} KB, RMK use {} KB({} sectors) starting from 0x{:X} as storage",
            flash.capacity() / 1024,
            (F::ERASE_SIZE * storage_config.num_sectors as usize) / 1024,
            storage_config.num_sectors,
            storage_range.start,
        );

        let mut storage = Self {
            flash: MapStorage::new(flash, MapConfig::new(storage_range.clone()), make_cache()),
            buffer: [0; BUFFER_SIZE],
        };

        let stored = storage.fetch(StorageKey::storage_config()).await;
        let schema_matched =
            !storage_config.clear_storage && matches!(stored, Ok(Some(schema_hash)) if schema_hash == SCHEMA_HASH);
        if !schema_matched {
            debug!("Clearing storage!");
            // An erase never invalidates the cache the probing `fetch` filled, so rebuild the map
            // with a fresh one. Nothing else is written back: reads now miss and the RAM defaults stand.
            let (mut raw, _) = storage.flash.destroy();
            let _ = raw.erase(storage_range.start, storage_range.end).await;
            storage.flash = MapStorage::new(raw, MapConfig::new(storage_range), make_cache());
            let _ = storage.put(StorageKey::storage_config(), &SCHEMA_HASH).await;
        }

        (storage, schema_matched)
    }

    async fn run_storage(&mut self) -> ! {
        loop {
            let (message, reply_id) = FLASH_CHANNEL.receive().await;
            let result = match message {
                FlashOperationMessage::Store(key, bytes) => self
                    .put_raw(key, bytes.as_slice())
                    .await
                    .map(|_| None)
                    .map_err(print_storage_error),
                FlashOperationMessage::Read(key) => self
                    .flash
                    .fetch_item::<&[u8]>(&mut self.buffer, &key)
                    .await
                    .map_err(print_storage_error)
                    .and_then(|raw| {
                        raw.map(|bytes| {
                            StoredBytes::from_slice(bytes).ok_or_else(|| error!("Stored item {:?} exceeds buffer", key))
                        })
                        .transpose()
                    }),
                FlashOperationMessage::Reset => {
                    let _ = self.flash.erase_all().await;
                    reboot_keyboard();
                    // Only `std` returns from reboot; the cache no longer describes the flash, so serve nothing.
                    core::future::pending().await
                }
            };
            if let Some(id) = reply_id {
                REPLY.signal((id, result));
            }
        }
    }
}

impl<F: AsyncNorFlash, C: CacheImpl<StorageKey>> crate::core_traits::Runnable for StorageInner<F, C> {
    async fn run(&mut self) -> ! {
        crate::poll_separately(core::pin::pin!(self.run_storage())).await
    }
}

pub struct Storage<F: AsyncNorFlash> {
    inner: StorageInner<F, DefaultCache>,
    #[cfg(feature = "host")]
    pub(crate) clear_layout: bool,
}

impl<F: AsyncNorFlash> Storage<F> {
    pub async fn new(flash: F, storage_config: &StorageConfig) -> Self {
        let make_cache = || {
            #[cfg(not(feature = "host"))]
            {
                Cache::new_uncached()
            }
            #[cfg(feature = "host")]
            {
                Cache::new(
                    CalculatedPageStates::new(storage_config.num_sectors as usize),
                    ArrayPagePointers::new(),
                    ArrayKeyPointers::new(),
                )
            }
        };
        let (inner, schema_matched) = StorageInner::new(flash, storage_config, make_cache).await;
        let _ = schema_matched;
        Self {
            inner,
            // After a full erase reads already miss and compiled-in defaults stand, so nothing
            // needs to be overwritten by `clear_layout`.
            #[cfg(feature = "host")]
            clear_layout: schema_matched && storage_config.clear_layout,
        }
    }

    #[cfg(feature = "host")]
    pub(crate) async fn for_each_item(
        &mut self,
        mut f: impl FnMut(StorageKey, &[u8]) -> Result<(), postcard::Error>,
    ) -> Result<(), ()> {
        let mut key_iterator = self
            .inner
            .flash
            .fetch_all_items(&mut self.inner.buffer)
            .await
            .map_err(print_storage_error)?;

        while let Some((key, bytes)) = key_iterator
            .next::<&[u8]>(&mut self.inner.buffer)
            .await
            .map_err(print_storage_error)?
        {
            f(key, bytes).map_err(|_| log_decode_error(key))?;
        }

        Ok(())
    }

    #[cfg(feature = "host")]
    pub(crate) async fn erase_all(&mut self) {
        self.inner.flash.erase_all().await.ok();
    }

    #[cfg(any(test, feature = "host"))]
    pub(crate) fn put<V: serde::Serialize>(
        &mut self,
        key: EntryKey<V>,
        value: &V,
    ) -> impl Future<Output = Result<(), SSError<F::Error>>> + use<'_, F, V> {
        self.inner.put(key, value)
    }

    #[cfg(test)]
    async fn fetch<V: serde::de::DeserializeOwned>(&mut self, key: EntryKey<V>) -> Result<Option<V>, ()> {
        self.inner.fetch(key).await
    }
}

impl<F: AsyncNorFlash> crate::core_traits::Runnable for Storage<F> {
    async fn run(&mut self) -> ! {
        crate::poll_separately(core::pin::pin!(self.inner.run_storage())).await
    }
}

pub(crate) fn print_storage_error<E: NorFlashError>(e: SSError<E>) {
    match e {
        // The kind, not the driver's error: `Debug2Format` would link `core::fmt` for every flash driver.
        SSError::Storage { value: e } => match e.kind() {
            NorFlashErrorKind::NotAligned => error!("Flash error: not aligned"),
            NorFlashErrorKind::OutOfBounds => error!("Flash error: out of bounds"),
            _ => error!("Flash error"),
        },
        SSError::FullStorage => error!("Storage is full"),
        SSError::Corrupted {} => error!("Storage is corrupted"),
        SSError::BufferTooBig => error!("Buffer too big"),
        SSError::BufferTooSmall(x) => error!("Buffer too small, needs {} bytes", x),
        SSError::SerializationError(e) => error!("Map value error: {}", e),
        SSError::ItemTooBig => error!("Item too big"),
        _ => error!("Unknown storage error"),
    }
}

/// Test-only: forget queued requests and any pending reply, so a test starts clean.
#[cfg(any(test, feature = "std"))]
pub(crate) fn clear_flash_channel() {
    FLASH_CHANNEL.clear();
    REPLY.reset();
}

/// Test-only stand-in for the storage task when a simulation has no flash: every
/// write lands, every read is absent, so nothing blocks on a never-serviced queue.
#[cfg(any(test, feature = "std"))]
pub(crate) async fn drain_flash_channel() {
    loop {
        if let (_, Some(id)) = FLASH_CHANNEL.receive().await {
            REPLY.signal((id, Ok(None)))
        }
    }
}

#[cfg(test)]
mod tests {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    use embassy_futures::select::{Either, select};
    use rmk_types::connection::ConnectionType;
    #[cfg(feature = "host")]
    use rmk_types::constants::MACRO_CHUNK_SIZE;
    use sequential_storage::cache::Cache;
    use sequential_storage::map::{Key as MapKey, MapConfig, MapStorage};

    #[cfg(all(feature = "_ble", feature = "split"))]
    use super::schema::PeerAddress;
    use super::*;
    #[cfg(feature = "host")]
    use crate::config::BehaviorConfig as RuntimeBehaviorConfig;
    use crate::config::StorageConfig as RuntimeStorageConfig;
    use crate::test_support::test_block_on as block_on;

    /// 16 KB of byte-writable flash in 4 KB sectors, the geometry `STORAGE_RANGE` is cut from.
    type Part = crate::test_support::InMemoryFlash<16_384, 4_096, 1>;
    type TestFlash = BlockingAsync<Part>;

    fn entry<V: serde::Serialize>(key: EntryKey<V>, value: &V) -> (StorageKey, StoredBytes) {
        (key.0, StoredBytes::encode(value).unwrap())
    }

    // The primitive tests below poll by hand: `test_block_on` re-polls with a noop waker
    // every step, so it would also pass a primitive that loses wake-ups.
    fn take_request_id() -> u8 {
        match FLASH_CHANNEL.try_receive() {
            Ok((_, Some(id))) => id,
            other => panic!("expected a request that wants a reply, got {other:?}"),
        }
    }

    #[test]
    fn request_skips_a_cancelled_predecessors_reply() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();

        let stale = {
            let mut first = pin!(read(StorageKey::storage_config()));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            take_request_id()
            // Dropped after `send`: the lock is released, the reply still arrives.
        };

        let mut second = pin!(read(StorageKey::storage_config()));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let live = take_request_id();
        assert_ne!(stale, live);

        REPLY.signal((stale, Ok(None)));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        REPLY.signal((live, Ok(None)));
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(None))));
    }

    #[test]
    fn second_requester_waits_for_the_first_reply() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();

        let mut first = pin!(read(StorageKey::storage_config()));
        let mut second = pin!(store(StorageKey::layout_option(), 1));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        // Only the lock holder's message is in flight.
        let id = take_request_id();
        assert!(FLASH_CHANNEL.try_receive().is_err());

        REPLY.signal((id, Ok(None)));
        assert!(matches!(first.as_mut().poll(&mut cx), Poll::Ready(Ok(None))));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            FLASH_CHANNEL.try_receive(),
            Ok((FlashOperationMessage::Store(StorageKey::LayoutOption, _), Some(_)))
        ));
    }

    #[cfg(all(feature = "_ble", feature = "split"))]
    #[test]
    fn peer_address_write_waits_for_its_own_reply() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();
        let (key, bytes) = entry(StorageKey::layout_option(), &42);
        FLASH_CHANNEL
            .try_send((FlashOperationMessage::Store(key, bytes), None))
            .unwrap();

        let mut write = pin!(store(StorageKey::peer_address(0), PeerAddress::new(0, true, [1; 6])));
        assert!(write.as_mut().poll(&mut cx).is_pending());

        // The storage task sees the older fire-and-forget write first, then this one.
        assert!(matches!(
            FLASH_CHANNEL.try_receive(),
            Ok((FlashOperationMessage::Store(StorageKey::LayoutOption, _), None))
        ));
        let id = match FLASH_CHANNEL.try_receive() {
            Ok((FlashOperationMessage::Store(StorageKey::PeerAddress(0), _), Some(id))) => id,
            other => panic!("expected the peer address write, got {other:?}"),
        };
        assert!(write.as_mut().poll(&mut cx).is_pending());
        REPLY.signal((id, Ok(None)));
        assert!(matches!(write.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }

    // Boxed: the flash part is 16 KB by value and the `new` future copies it several times.
    async fn new_storage(flash: TestFlash) -> Storage<TestFlash> {
        new_storage_configured(flash, &RuntimeStorageConfig::default()).await
    }

    async fn new_storage_configured(flash: TestFlash, storage_config: &RuntimeStorageConfig) -> Storage<TestFlash> {
        Box::pin(Storage::new(flash, storage_config)).await
    }

    /// A schema hash written by some other firmware.
    const STALE_CONFIG: u32 = 0;

    const STORAGE_RANGE: core::ops::Range<u32> = (16_384 - 2 * 4_096) as u32..16_384u32;

    /// A flash holding `items`, written by an uncached map so `Storage::new` boots over them.
    async fn seeded(items: &[(StorageKey, StoredBytes)]) -> TestFlash {
        let mut map = MapStorage::<StorageKey, _, _>::new(
            async_flash_wrapper(Part::new()),
            MapConfig::new(STORAGE_RANGE),
            Cache::new_uncached(),
        );
        let mut buffer = [0u8; BUFFER_SIZE];
        for (key, data) in items {
            map.store_item(&mut buffer, key, &data.as_slice()).await.unwrap();
        }
        map.destroy().0
    }

    /// Run `body` against a live storage task over `part`. A clone is enough:
    /// every clone shares the same bytes.
    fn with_storage_task<T>(part: Part, body: impl Future<Output = T>) -> T {
        use crate::core_traits::Runnable;

        crate::test_support::clear_flash_channel();
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part)).await;
            match select(storage.run(), body).await {
                Either::First(never) => never,
                Either::Second(out) => out,
            }
        })
    }

    #[test]
    fn read_sees_write_queued_before_it() {
        with_storage_task(Part::new(), async {
            store_unchecked(StorageKey::connection_type(), ConnectionType::Usb).await;
            assert_eq!(read(StorageKey::connection_type()).await, Ok(Some(ConnectionType::Usb)));
            store_unchecked(StorageKey::connection_type(), ConnectionType::Ble).await;
            assert_eq!(read(StorageKey::connection_type()).await, Ok(Some(ConnectionType::Ble)));
        });
    }

    #[test]
    fn user_data_round_trips_through_its_slot() {
        with_storage_task(Part::new(), async {
            assert_eq!(read_user_data(3).await, None, "an untouched slot reads back empty");

            store_user_data(3, &[0xAA, 0x55]).await.unwrap();
            assert_eq!(read_user_data(3).await.as_deref(), Some(&[0xAA, 0x55][..]));

            // Slots are independent, and a second store replaces the first.
            store_user_data(4, &[1]).await.unwrap();
            store_user_data(3, &[9, 8, 7]).await.unwrap();
            assert_eq!(read_user_data(3).await.as_deref(), Some(&[9, 8, 7][..]));
            assert_eq!(read_user_data(4).await.as_deref(), Some(&[1][..]));

            assert!(
                store_user_data(3, &[0; USER_DATA_MAX_SIZE + 1]).await.is_err(),
                "too long for a slot, and nothing is written"
            );
        });
    }

    #[test]
    fn store_reports_its_own_failure() {
        let part = Part::new();
        with_storage_task(part.clone(), async {
            part.fail_writes(true);
            assert!(store(StorageKey::connection_type(), ConnectionType::Usb).await.is_err());
            // A failed write is not sticky: the next one answers for itself.
            part.fail_writes(false);
            assert!(store(StorageKey::connection_type(), ConnectionType::Usb).await.is_ok());
            assert_eq!(read(StorageKey::connection_type()).await, Ok(Some(ConnectionType::Usb)));
        });
    }

    // Without the rebuild in `Storage::new`, the cache still describes the pre-erase page layout
    // and the first store lands in a page whose marker is gone, invisible to an uncached map.
    #[test]
    fn reinit_writes_survive_a_fresh_map() {
        block_on(async {
            let flash = seeded(&[entry(StorageKey::storage_config(), &STALE_CONFIG)]).await;
            let mut storage = new_storage(flash).await;
            storage
                .put(StorageKey::connection_type(), &ConnectionType::Ble)
                .await
                .unwrap();

            let (flash, _) = storage.inner.flash.destroy();
            let mut fresh =
                MapStorage::<StorageKey, _, _>::new(flash, MapConfig::new(STORAGE_RANGE), Cache::new_uncached());
            let mut buffer = [0u8; BUFFER_SIZE];
            let raw = fresh
                .fetch_item::<&[u8]>(&mut buffer, &StorageKey::ConnectionType)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                postcard::from_bytes::<ConnectionType>(raw).unwrap(),
                ConnectionType::Ble
            );
        });
    }

    #[test]
    fn firmware_mismatch_reinitializes_storage() {
        block_on(async {
            let flash = seeded(&[
                entry(StorageKey::storage_config(), &STALE_CONFIG),
                entry(StorageKey::default_layer(), &7),
                entry(StorageKey::layout_option(), &42),
            ])
            .await;
            let mut storage = new_storage(flash).await;

            // The mismatch wiped the layout items; the config item was rewritten for this firmware.
            assert_eq!(storage.fetch(StorageKey::default_layer()).await, Ok(None));
            assert_eq!(storage.fetch(StorageKey::layout_option()).await, Ok(None));
            assert_eq!(storage.fetch(StorageKey::storage_config()).await, Ok(Some(SCHEMA_HASH)));
        });
    }

    /// A schema mismatch is the only thing that erases. It has to take the pairings with
    /// it, because an item written under another schema can decode as the wrong variant.
    #[test]
    fn schema_mismatch_drops_even_the_pairings() {
        block_on(async {
            let flash = seeded(&[
                entry(StorageKey::storage_config(), &STALE_CONFIG),
                entry(StorageKey::connection_type(), &ConnectionType::Ble),
            ])
            .await;
            let mut storage = new_storage(flash).await;
            assert_eq!(storage.fetch(StorageKey::connection_type()).await, Ok(None));
        });
    }

    #[cfg(feature = "host")]
    #[test]
    fn corrupt_layout_item_fails_read_from_storage() {
        use rmk_types::action::KeyAction;

        use crate::keymap::KeymapData;

        block_on(async {
            let flash = seeded(&[
                entry(StorageKey::storage_config(), &SCHEMA_HASH),
                (StorageKey::DefaultLayer, StoredBytes::from_slice(&[]).unwrap()),
            ])
            .await;
            let mut storage = new_storage(flash).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = RuntimeBehaviorConfig::default();
            assert!(data.read_from_storage(&mut storage, &mut behavior).await.is_err());
        });
    }

    /// Storage outranks the compiled-in keymap: an edit made over the host protocol survives
    /// both a reboot and a firmware built from another `keyboard.toml`. `clear_layout` is the
    /// only way to hand the compiled-in layout back the win, and it keeps the pairings.
    #[cfg(feature = "host")]
    #[test]
    fn stored_keymap_outranks_the_compiled_one_until_clear_layout() {
        use rmk_types::action::{Action, KeyAction};
        use rmk_types::keycode::{HidKeyCode, KeyCode};

        use crate::keymap::KeymapData;

        let a = KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A)));
        let b = KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::B)));
        let mut behavior = RuntimeBehaviorConfig::default();

        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage.put(StorageKey::keymap(0, 0, 0), &a).await.unwrap();
            storage
                .put(StorageKey::connection_type(), &ConnectionType::Ble)
                .await
                .unwrap();

            // A reboot into a firmware compiled with the other keymap: the stored edit still wins.
            let (flash, _) = storage.inner.flash.destroy();
            let mut storage = new_storage(flash).await;
            let mut data = KeymapData::new([[[b]]]);
            data.read_from_storage(&mut storage, &mut behavior).await.unwrap();
            assert_eq!(data.keymap[0][0][0], a);

            // `clear_layout` hands the compiled-in layout the win, and keeps the pairing.
            let clear_layout = RuntimeStorageConfig {
                clear_layout: true,
                ..RuntimeStorageConfig::default()
            };
            let (flash, _) = storage.inner.flash.destroy();
            let mut storage = new_storage_configured(flash, &clear_layout).await;
            assert!(storage.clear_layout, "a matching schema arms the layout rewrite");
            KeymapData::new([[[b]]]).write_to_storage(&mut storage, &behavior).await;

            let mut data = KeymapData::new([[[a]]]);
            data.read_from_storage(&mut storage, &mut behavior).await.unwrap();
            assert_eq!(data.keymap[0][0][0], b);
            assert_eq!(
                storage.fetch(StorageKey::connection_type()).await,
                Ok(Some(ConnectionType::Ble))
            );
        });
    }

    /// A `clear_layout` boot leaves every macro chunk in flash, so a later save must also
    /// write the chunks it empties, or the next boot loads the defaults' bytes back.
    #[cfg(feature = "host")]
    #[test]
    fn macro_edit_after_clear_layout_survives_the_next_boot() {
        use rmk_types::action::KeyAction;
        use rmk_types::keyboard_macros::MacroOp;

        use crate::config::PositionalConfig;
        use crate::core_traits::Runnable;
        use crate::keymap::{KeyMap, KeymapData};

        // 40 characters, so the default spills into chunk 1.
        static LONG: [MacroOp; 40] = [MacroOp::Char(b'a'); 40];
        static DEFAULTS: [&[MacroOp]; 1] = [&LONG];
        let behavior = || RuntimeBehaviorConfig {
            keyboard_macros: &DEFAULTS,
            ..RuntimeBehaviorConfig::default()
        };
        let positional = PositionalConfig::<1, 1>::default();
        let clear_layout = RuntimeStorageConfig {
            clear_layout: true,
            ..RuntimeStorageConfig::default()
        };

        block_on(async {
            // The first boot writes this firmware's schema, so the second honours `clear_layout`.
            let storage = new_storage(async_flash_wrapper(Part::new())).await;
            let (flash, _) = storage.inner.flash.destroy();
            let mut storage = new_storage_configured(flash, &clear_layout).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut b = behavior();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut b, &positional).await;

            // The host shortens macro 0, emptying chunk 1.
            let mut shorter = [0u8; 2 * MACRO_CHUNK_SIZE];
            shorter[0] = b'b';
            crate::test_support::clear_flash_channel();
            let save = async {
                let changed = keymap.macros(|m| m.write(0, &shorter));
                crate::keymap::macros::persist(&keymap, changed).await.unwrap();
                keymap.macros(|m| m.bytes().to_vec())
            };
            let saved = match select(storage.run(), save).await {
                Either::First(never) => never,
                Either::Second(bytes) => bytes,
            };

            let (flash, _) = storage.inner.flash.destroy();
            let mut storage = new_storage(flash).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut b = behavior();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut b, &positional).await;
            assert_eq!(keymap.macros(|m| m.bytes().to_vec()), saved);
        });
    }

    // Postcard tags are declaration positions: inserting or reordering a variant shifts every
    // later tag and misreads storage written by the same commit. `StorageKey` is append-only.
    #[test]
    fn storage_variant_order_is_pinned() {
        let keys = [
            StorageKey::storage_config().0,
            StorageKey::default_layer().0,
            StorageKey::layout_option().0,
            StorageKey::behavior_config().0,
            StorageKey::connection_type().0,
            #[cfg(feature = "host")]
            StorageKey::macro_chunk(5).0,
            #[cfg(feature = "host")]
            StorageKey::keymap(2, 3, 4).0,
            #[cfg(feature = "host")]
            StorageKey::encoder(1, 5).0,
            #[cfg(feature = "host")]
            StorageKey::combo(6).0,
            #[cfg(feature = "host")]
            StorageKey::fork(7).0,
            #[cfg(feature = "host")]
            StorageKey::morse(8).0,
            #[cfg(all(feature = "_ble", feature = "split"))]
            StorageKey::peer_address(9).0,
            #[cfg(feature = "_ble")]
            StorageKey::active_ble_profile().0,
            #[cfg(feature = "_ble")]
            StorageKey::bond_info(10).0,
            StorageKey::user_data(11).0,
            #[cfg(feature = "host")]
            StorageKey::auto_mouse_layer(12).0,
            #[cfg(feature = "host")]
            StorageKey::sticky_profile(13).0,
        ];
        let mut buffer = [0u8; 64];
        for (tag, key) in keys.iter().enumerate() {
            let size = MapKey::serialize_into(key, &mut buffer).unwrap();
            assert_eq!(buffer[0], tag as u8, "{key:?}");
            assert_eq!(MapKey::deserialize_from(&buffer[..size]).unwrap(), (*key, size));
        }
    }

    // A stored LayoutOption must reach the Vial GUI after a power cycle: `KeymapData::read_from_storage`
    // restores it, `KeyMap::new` copies it where `GetKeyboardValue` reads. Drop either, get 0.
    #[cfg(feature = "vial")]
    #[test]
    fn layout_option_restored_from_storage() {
        use rmk_types::action::KeyAction;

        use crate::config::BehaviorConfig;
        use crate::keymap::{KeyMap, KeymapData};

        block_on(async {
            // A matching config item keeps the stored records across the boot.
            let flash = seeded(&[
                entry(StorageKey::storage_config(), &SCHEMA_HASH),
                entry(StorageKey::layout_option(), &42),
            ])
            .await;
            let mut storage = new_storage(flash).await;

            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = BehaviorConfig::default();
            data.read_from_storage(&mut storage, &mut behavior).await.unwrap();

            let positional = crate::config::PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;

            assert_eq!(keymap.layout_option(), 42);
        });
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn max_size_profile_info_fits_in_storage_buffer() {
        use bt_hci::param::{AddrKind, BdAddr};
        use postcard::experimental::max_size::MaxSize;
        use trouble_host::prelude::{Address, Identity, SecurityLevel};
        use trouble_host::{BondInformation, IdentityResolvingKey, LongTermKey};

        use super::schema::{CCCD_TABLE_SIZE, ProfileInfo};

        let stored = ProfileInfo {
            profile: u8::MAX,
            removed: true,
            info: BondInformation::new(
                Identity {
                    addr: Address::random([0xFF; 6]),
                    irk: IdentityResolvingKey::new(u128::MAX),
                },
                LongTermKey(u128::MAX),
                SecurityLevel::EncryptedAuthenticated,
                true,
            ),
            cccd_table: heapless::Vec::from_slice(&[0xFF; CCCD_TABLE_SIZE]).unwrap(),
        };

        let encoded = StoredBytes::encode(&stored).unwrap();
        assert_eq!(encoded.as_slice().len(), ProfileInfo::POSTCARD_MAX_SIZE);
        let mut bad_security_level = encoded.as_slice().to_vec();
        bad_security_level[42] = 3;
        assert!(StorageKey::bond_info(0).decode(&bad_security_level).is_err());

        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            for (i, (addr, irk, sec, bonded)) in [
                (
                    Address::random([0xFF; 6]),
                    IdentityResolvingKey::new(u128::MAX),
                    SecurityLevel::EncryptedAuthenticated,
                    true,
                ),
                (
                    Address::new(AddrKind::PUBLIC, BdAddr::new([1, 2, 3, 4, 5, 6])),
                    None,
                    SecurityLevel::Encrypted,
                    true,
                ),
                (
                    Address::new(AddrKind::RESOLVABLE_PRIVATE_OR_RANDOM, BdAddr::new([0; 6])),
                    IdentityResolvingKey::new(1),
                    SecurityLevel::NoEncryption,
                    false,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let item = ProfileInfo {
                    profile: i as u8,
                    removed: i == 0,
                    info: BondInformation::new(Identity { addr, irk }, LongTermKey(i as u128), sec, bonded),
                    cccd_table: if i == 0 {
                        heapless::Vec::from_slice(&[0xFF; CCCD_TABLE_SIZE]).unwrap()
                    } else {
                        heapless::Vec::new()
                    },
                };
                storage.put(StorageKey::bond_info(i as u8), &item).await.unwrap();
                let fetched = storage.fetch(StorageKey::bond_info(i as u8)).await.unwrap();
                assert_eq!(fetched, Some(item));
            }
        });
    }

    #[cfg(feature = "host")]
    #[test]
    fn max_size_auto_mouse_layer_fits_in_storage_buffer() {
        use rmk_types::action::Action;
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::keycode::{ConsumerKey, KeyCode};

        let mut deactivate_except = KeyGroup::from_builtin(BuiltinKeyGroup::MOUSE | BuiltinKeyGroup::LEFT_HAND);
        for _ in 0..crate::KEY_GROUP_ITEMS {
            deactivate_except
                .keys
                .push(KeyGroupItem::Action(Action::Key(KeyCode::Consumer(
                    ConsumerKey::PlayPause,
                ))))
                .unwrap();
        }
        let stored = crate::config::behavior::AutoMouseLayer {
            device_id: Some(u8::MAX),
            target_layer: u8::MAX,
            timeout_ms: u32::MAX,
            threshold: u16::MAX,
            deactivate_on_key: true,
            deactivate_except,
            reset_timeout_on_key: true,
        };

        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage.put(StorageKey::auto_mouse_layer(0), &stored).await.unwrap();
            let fetched = storage.fetch(StorageKey::auto_mouse_layer(0)).await.unwrap();
            assert_eq!(fetched, Some(stored));
        });
    }

    #[cfg(feature = "host")]
    #[test]
    fn auto_mouse_layer_and_deactivate_except_persist_across_reboot_and_clear_layout() {
        use embassy_time::Duration;
        use rmk_types::action::{Action, KeyAction};
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::key_position::{Hand, KeyPos};
        use rmk_types::keycode::{HidKeyCode, KeyCode};

        use crate::config::behavior::AutoMouseLayer;
        use crate::config::{AutoMouseLayerConfig, BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEventSource;
        use crate::host::context::KeyboardContext;
        use crate::keymap::{KeyMap, KeymapData};

        static DEFAULT_CUSTOM: KeyGroup = KeyGroup::from_array(
            BuiltinKeyGroup::MOUSE,
            [KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)))],
        );

        let default_behavior = || {
            let mut behavior = BehaviorConfig::default();
            behavior
                .auto_mouse_layer
                .push(
                    AutoMouseLayerConfig::new(Some(0), 1, Duration::from_millis(500), 1)
                        .with_deactivate_on_key(KeyGroup::mouse()),
                )
                .unwrap();
            behavior
                .auto_mouse_layer
                .push(
                    AutoMouseLayerConfig::new(Some(1), 2, Duration::from_millis(600), 2)
                        .with_deactivate_on_key(&DEFAULT_CUSTOM),
                )
                .unwrap();
            behavior
        };

        let edited_deactivate_except = KeyGroup::from_array(
            BuiltinKeyGroup::LEFT_HAND | BuiltinKeyGroup::MODIFIER,
            [
                KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Space))),
                KeyGroupItem::Pos(KeyPos { row: 0, col: 0 }),
            ],
        );

        let part = Part::new();
        let positional = PositionalConfig { hand: [[Hand::Left]] };

        // Boot 1: apply runtime edits via KeyboardContext (written to flash by storage task).
        with_storage_task(part.clone(), async {
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = default_behavior();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let ctx = KeyboardContext::new(&keymap);

            let updated_0 = AutoMouseLayer {
                device_id: Some(0),
                target_layer: 3,
                timeout_ms: 900,
                threshold: 4,
                deactivate_on_key: false,
                deactivate_except: edited_deactivate_except.clone(),
                reset_timeout_on_key: false,
            };
            assert!(ctx.set_auto_mouse_layer(0, updated_0).await.unwrap());

            // Explicitly clear entry 1's deactivate_except to empty so reboot must not restore Mouse/LCtrl.
            let updated_1 = AutoMouseLayer {
                device_id: Some(1),
                target_layer: 2,
                timeout_ms: 750,
                threshold: 3,
                deactivate_on_key: false,
                deactivate_except: KeyGroup::new(),
                reset_timeout_on_key: false,
            };
            assert!(ctx.set_auto_mouse_layer(1, updated_1).await.unwrap());
        });

        // Boot 2: reboot with fresh RAM + defaults; stored values and empty deactivate_except must survive.
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = default_behavior();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;

            let cfg0 = keymap.get_auto_mouse_layer(0).unwrap();
            assert_eq!(cfg0.target_layer, 3);
            assert_eq!(cfg0.timeout_ms, 900);
            assert_eq!(cfg0.threshold, 4);
            assert!(!cfg0.deactivate_on_key);
            assert!(!cfg0.reset_timeout_on_key);
            assert_eq!(cfg0.deactivate_except, edited_deactivate_except);
            assert!(keymap.matches_auto_mouse_deactivate_except(
                0,
                Action::Key(KeyCode::Hid(HidKeyCode::Space)),
                KeyboardEventSource::key_pos(1, 1),
            ));
            assert!(keymap.matches_auto_mouse_deactivate_except(
                0,
                Action::Key(KeyCode::Hid(HidKeyCode::A)),
                KeyboardEventSource::key_pos(0, 0),
            ));
            assert!(!keymap.matches_auto_mouse_deactivate_except(
                0,
                Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1)),
                KeyboardEventSource::key_pos(1, 1),
            ));

            let cfg1 = keymap.get_auto_mouse_layer(1).unwrap();
            assert_eq!(cfg1.timeout_ms, 750);
            assert_eq!(cfg1.threshold, 3);
            assert!(cfg1.deactivate_except.is_empty());
            assert!(!keymap.matches_auto_mouse_deactivate_except(
                1,
                Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn1)),
                KeyboardEventSource::key_pos(0, 0),
            ));
            assert!(!keymap.matches_auto_mouse_deactivate_except(
                1,
                Action::Key(KeyCode::Hid(HidKeyCode::LCtrl)),
                KeyboardEventSource::key_pos(0, 0),
            ));
        });

        // Boot 3: `clear_layout` rewrites compiled-in defaults over the stored edits.
        block_on(async {
            let mut storage = new_storage_configured(
                async_flash_wrapper(part.clone()),
                &RuntimeStorageConfig {
                    clear_layout: true,
                    ..RuntimeStorageConfig::default()
                },
            )
            .await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = default_behavior();
            let _keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
        });

        // Boot 4: normal boot after `clear_layout` sees the compiled-in defaults again.
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = default_behavior();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;

            let cfg0 = keymap.get_auto_mouse_layer(0).unwrap();
            assert_eq!(cfg0.target_layer, 1);
            assert_eq!(cfg0.timeout_ms, 500);
            assert!(cfg0.deactivate_on_key);
            assert_eq!(cfg0.deactivate_except, *KeyGroup::mouse());

            let cfg1 = keymap.get_auto_mouse_layer(1).unwrap();
            assert_eq!(cfg1.timeout_ms, 600);
            assert_eq!(cfg1.deactivate_except, DEFAULT_CUSTOM);
        });
    }

    #[cfg(feature = "rynk")]
    #[test]
    fn clear_layout_restores_the_compiled_sticky_profiles() {
        use rmk_types::action::{Action, KeyAction};
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::keycode::{HidKeyCode, KeyCode};
        use rmk_types::sticky::{
            STICKY_PROFILE_DEFAULT, StickyOnKeyReleaseMode, StickyProfile, StickyReleaseConditions,
        };

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::host::context::KeyboardContext;
        use crate::keymap::{KeyMap, KeymapData};

        static TAB: KeyGroup = KeyGroup::from_array(
            BuiltinKeyGroup::MODIFIER,
            [KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab)))],
        );
        static ESC: KeyGroup = KeyGroup::from_array(
            BuiltinKeyGroup::EMPTY,
            [KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Escape)))],
        );
        let default_release = StickyReleaseConditions {
            key: StickyOnKeyReleaseMode::AfterPress,
            layer_change: true,
        };
        let named_release = StickyReleaseConditions {
            key: StickyOnKeyReleaseMode::BeforePress,
            layer_change: false,
        };
        let compiled = || {
            let mut behavior = BehaviorConfig::default();
            behavior.sticky_key.default_profile = crate::config::StickyProfile {
                release_on: default_release,
                ignore: Some(&TAB),
                wait_timeout_ms: 4000,
                hold_timeout_ms: 200,
            };
            behavior
                .sticky_key
                .profiles
                .push(crate::config::StickyProfile {
                    release_on: named_release,
                    ignore: Some(&ESC),
                    wait_timeout_ms: 5000,
                    hold_timeout_ms: 150,
                })
                .unwrap();
            behavior
        };
        let expected_default = StickyProfile {
            release_on: default_release,
            ignore: TAB.clone(),
            wait_timeout_ms: 4000,
            hold_timeout_ms: 200,
        };
        let expected_named = StickyProfile {
            release_on: named_release,
            ignore: ESC.clone(),
            wait_timeout_ms: 5000,
            hold_timeout_ms: 150,
        };
        let part = Part::new();
        let positional = PositionalConfig::default();

        with_storage_task(part.clone(), async {
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = compiled();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let ctx = KeyboardContext::new(&keymap);
            // Slot 0 is the named profile; slot 1 is free and starts as `StickyProfile::default()`.
            assert_eq!(keymap.get_sticky_profile(1), Some(StickyProfile::default()));
            assert_eq!(ctx.set_sticky_profile(0, StickyProfile::default()).await, Ok(true));
            assert_eq!(ctx.set_sticky_profile(1, expected_named.clone()).await, Ok(true));
            assert_eq!(
                ctx.set_sticky_profile(STICKY_PROFILE_DEFAULT, StickyProfile::default())
                    .await,
                Ok(true)
            );
        });
        // The edits outlast a reboot, `clear_layout` restores compiled defaults and clears free slots.
        for (clear_layout, default, named, free) in [
            (
                false,
                StickyProfile::default(),
                StickyProfile::default(),
                expected_named.clone(),
            ),
            (
                true,
                expected_default.clone(),
                expected_named.clone(),
                StickyProfile::default(),
            ),
            (false, expected_default, expected_named, StickyProfile::default()),
        ] {
            block_on(async {
                let config = RuntimeStorageConfig {
                    clear_layout,
                    ..RuntimeStorageConfig::default()
                };
                let mut storage = new_storage_configured(async_flash_wrapper(part.clone()), &config).await;
                let mut data = KeymapData::new([[[KeyAction::No]]]);
                let mut behavior = compiled();
                let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
                assert_eq!(keymap.get_sticky_profile(STICKY_PROFILE_DEFAULT), Some(default));
                assert_eq!(keymap.get_sticky_profile(0), Some(named));
                assert_eq!(keymap.get_sticky_profile(1), Some(free));
            });
        }
    }

    #[cfg(feature = "rynk")]
    #[test]
    fn read_from_storage_preserves_builtin_key_groups_when_pool_is_exhausted() {
        use rmk_types::action::KeyAction;
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::key_position::KeyPos;
        use rmk_types::sticky::{STICKY_PROFILE_DEFAULT, StickyProfile};

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        // 5 full 16-item sticky ignores need 80 entries, exceeding the 64-entry test pool.
        let part = Part::new();
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            for (slot_no, idx) in [0u8, 1, 2, 3, STICKY_PROFILE_DEFAULT].into_iter().enumerate() {
                let mut ignore = KeyGroup::from_builtin(BuiltinKeyGroup::MODIFIER);
                for col in 0..crate::KEY_GROUP_ITEMS {
                    ignore
                        .keys
                        .push(KeyGroupItem::Pos(KeyPos {
                            row: slot_no as u8,
                            col: col as u8,
                        }))
                        .unwrap();
                }
                let profile = StickyProfile {
                    ignore,
                    ..StickyProfile::default()
                };
                storage.put(StorageKey::sticky_profile(idx), &profile).await.unwrap();
            }
        });

        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::default();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
            let mut full = 0usize;
            let mut dropped_custom = 0usize;
            for idx in [0u8, 1, 2, 3, STICKY_PROFILE_DEFAULT] {
                let p = keymap.get_sticky_profile(idx).unwrap();
                assert_eq!(
                    p.ignore.builtin,
                    BuiltinKeyGroup::MODIFIER,
                    "slot {idx} must retain built-in group even when custom items overflow"
                );
                if p.ignore.keys.len() == crate::KEY_GROUP_ITEMS {
                    full += 1;
                } else {
                    assert!(
                        p.ignore.keys.is_empty(),
                        "slot {idx} should drop custom items atomically"
                    );
                    dropped_custom += 1;
                }
            }
            assert_eq!(full, 4);
            assert_eq!(dropped_custom, 1);
            assert_eq!(keymap.key_group_pool_usage(), crate::KEY_GROUP_POOL_SIZE as u16);
        });
    }

    #[cfg(not(feature = "host"))]
    #[test]
    fn non_host_storage_skips_cache() {
        use sequential_storage::cache::key_pointers::ArrayKeyPointers;
        use sequential_storage::cache::page_pointers::ArrayPagePointers;
        use sequential_storage::cache::page_states::CalculatedPageStates;

        type Cached = StorageInner<
            TestFlash,
            Cache<CalculatedPageStates, ArrayPagePointers<32>, ArrayKeyPointers<StorageKey, 32>, StorageKey>,
        >;
        assert!(core::mem::size_of::<Storage<TestFlash>>() < core::mem::size_of::<Cached>());
    }

    #[cfg(any(feature = "split", feature = "dongle"))]
    #[test]
    fn storage_without_keymap_skips_cache_and_round_trips() {
        use crate::core_traits::Runnable;

        crate::test_support::clear_flash_channel();
        block_on(async {
            let mut storage = Box::pin(new_storage_without_keymap(
                async_flash_wrapper(Part::new()),
                RuntimeStorageConfig::default(),
            ))
            .await;
            // Compare against `StorageInner<_, DefaultCache>` (not `Storage`, which adds `clear_layout`).
            #[cfg(feature = "host")]
            assert!(core::mem::size_of_val(&storage) < core::mem::size_of::<StorageInner<TestFlash, DefaultCache>>());

            match select(storage.run(), async {
                store(StorageKey::connection_type(), ConnectionType::Ble).await.unwrap();
                assert_eq!(read(StorageKey::connection_type()).await, Ok(Some(ConnectionType::Ble)));
            })
            .await
            {
                Either::First(never) => never,
                Either::Second(()) => {}
            }
        });
    }

    #[cfg(feature = "vial")]
    #[test]
    fn vial_one_shot_timeout_persists_in_default_sticky_profile() {
        use rmk_types::action::{Action, KeyAction};
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::keycode::{HidKeyCode, KeyCode};
        use rmk_types::sticky::{STICKY_PROFILE_DEFAULT, StickyOnKeyReleaseMode, StickyReleaseConditions};

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEventSource;
        use crate::host::context::KeyboardContext;
        use crate::keymap::{KeyMap, KeymapData};

        static TAB: KeyGroup = KeyGroup::from_array(
            BuiltinKeyGroup::MODIFIER,
            [KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab)))],
        );
        let default_release = StickyReleaseConditions {
            key: StickyOnKeyReleaseMode::AfterPress,
            layer_change: true,
        };
        let compiled = || {
            let mut behavior = BehaviorConfig::default();
            behavior.sticky_key.default_profile = crate::config::StickyProfile {
                release_on: default_release,
                ignore: Some(&TAB),
                wait_timeout_ms: 4000,
                hold_timeout_ms: 200,
            };
            behavior
        };
        let part = Part::new();
        let positional = PositionalConfig::default();

        with_storage_task(part.clone(), async {
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = compiled();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let ctx = KeyboardContext::new(&keymap);
            ctx.set_one_shot_timeout(1234).await.unwrap();
            ctx.set_combo_timeout(333).await.unwrap();
        });

        for (clear_layout, expected_timeout) in [(false, 1234), (true, 4000), (false, 4000)] {
            block_on(async {
                let config = RuntimeStorageConfig {
                    clear_layout,
                    ..RuntimeStorageConfig::default()
                };
                let mut storage = new_storage_configured(async_flash_wrapper(part.clone()), &config).await;
                let mut data = KeymapData::new([[[KeyAction::No]]]);
                let mut behavior = compiled();
                let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
                assert_eq!(keymap.one_shot_timeout(), expected_timeout);
                let stored = storage
                    .fetch(StorageKey::sticky_profile(STICKY_PROFILE_DEFAULT))
                    .await
                    .unwrap()
                    .expect("default sticky profile should be stored");
                assert_eq!(stored.wait_timeout_ms, expected_timeout);
                assert_eq!(stored.release_on, default_release);
                assert_eq!(stored.hold_timeout_ms, 200);
                assert_eq!(
                    keymap.sticky_profile(STICKY_PROFILE_DEFAULT).release_on,
                    default_release
                );
                assert_eq!(keymap.sticky_profile(STICKY_PROFILE_DEFAULT).hold_timeout_ms, 200);
                assert!(keymap.matches_sticky_ignore(
                    STICKY_PROFILE_DEFAULT,
                    Action::Key(KeyCode::Hid(HidKeyCode::Tab)),
                    KeyboardEventSource::key_pos(0, 0),
                ));
            });
        }
    }
}
