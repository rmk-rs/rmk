//! Combine adjacent key records in one MPSL write, preserving their on-flash layout.

use embedded_storage_async::nor_flash::{ErrorType, NorFlash, ReadNorFlash};
use rmk_types::action::KeyAction;

use super::{MapConfig, MapStorage, SSError, Storage, StorageItem, storage_cache};

impl<F: NorFlash> Storage<F> {
    pub(super) async fn put_keys(&mut self, changes: &[(u8, u8, u8, KeyAction)]) -> Result<(), SSError<F::Error>> {
        self.flash.flash().combine = true;
        let result = async {
            for &(layer, row, col, action) in changes {
                self.put(StorageItem::Keymap {
                    layer,
                    row,
                    col,
                    action,
                })
                .await?;
            }
            self.flash
                .flash()
                .flush()
                .await
                .map_err(|value| SSError::Storage { value })
        }
        .await;
        self.flash.flash().combine = false;
        if result.is_err() {
            // A trailing write may have failed after the map advanced its cached pointers.
            let raw = self.flash.flash().inner.take().unwrap();
            let range = self.flash.flash_range();
            let cache = storage_cache(range.len() / F::ERASE_SIZE);
            self.flash = MapStorage::new(Media::new(raw), MapConfig::new(range), cache);
        }
        result
    }
}

const LINE: usize = 16;
const CAPACITY: usize = super::KEYS_PER_WRITE * 2 * LINE;

// MPSL reads its source buffer as u32s.
#[repr(C, align(4))]
pub(super) struct Media<F> {
    bytes: [u8; CAPACITY],
    pub(super) inner: Option<F>,
    start: u32,
    len: usize,
    combine: bool,
}

impl<F: NorFlash> Media<F> {
    pub(super) fn new(flash: F) -> Self {
        Self {
            bytes: [0; CAPACITY],
            inner: Some(flash),
            start: 0,
            len: 0,
            combine: false,
        }
    }

    async fn flush(&mut self) -> Result<(), F::Error> {
        let len = core::mem::take(&mut self.len);
        if len != 0 {
            self.inner
                .as_mut()
                .unwrap()
                .write(self.start, &self.bytes[..len])
                .await?;
        }
        Ok(())
    }
}

impl<F: NorFlash> ErrorType for Media<F> {
    type Error = F::Error;
}

impl<F: NorFlash> ReadNorFlash for Media<F> {
    const READ_SIZE: usize = F::READ_SIZE;

    fn capacity(&self) -> usize {
        self.inner.as_ref().unwrap().capacity()
    }

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.flush().await?;
        self.inner.as_mut().unwrap().read(offset, bytes).await
    }
}

impl<F: NorFlash> NorFlash for Media<F> {
    const ERASE_SIZE: usize = F::ERASE_SIZE;
    const WRITE_SIZE: usize = F::WRITE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.flush().await?;
        self.inner.as_mut().unwrap().erase(from, to).await
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if !self.combine || F::WRITE_SIZE != LINE || bytes.len() > CAPACITY {
            self.flush().await?;
            return self.inner.as_mut().unwrap().write(offset, bytes).await;
        }
        if self.len + bytes.len() > CAPACITY
            || offset != self.start + self.len as u32
            || (offset as usize).is_multiple_of(F::ERASE_SIZE)
        {
            self.flush().await?;
        }
        if self.len == 0 {
            self.start = offset;
        }
        self.bytes[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}
