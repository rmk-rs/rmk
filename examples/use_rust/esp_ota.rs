//! ESP-IDF app-only OTA with two slots and a separate RMK data partition.
use core::cell::RefCell;

use embedded_storage_async::nor_flash::{ErrorType, NorFlash, ReadNorFlash};
use esp_bootloader_esp_idf::ota::OtaImageState;
use esp_bootloader_esp_idf::ota_updater::OtaUpdater;
use esp_bootloader_esp_idf::partitions::{
    AppPartitionSubType as App, Error, FlashRegion, FlashStorage, PARTITION_TABLE_MAX_LEN, PartitionEntry,
    PartitionType, read_partition_table,
};
use rmk::dfu::{DfuBoot, FlashDfuHandler};

type Flash = RefCell<FlashStorage<'static>>;

#[derive(Clone, Copy)]
pub struct Region<'a>(&'a Flash, PartitionEntry);

impl ErrorType for Region<'_> {
    type Error = Error;
}

impl ReadNorFlash for Region<'_> {
    const READ_SIZE: usize = 1;
    fn capacity(&self) -> usize {
        self.1.len() as usize
    }
    async fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Error> {
        self.1.as_flash_region(&mut self.0.borrow_mut())?.read(offset, buf)
    }
}

impl NorFlash for Region<'_> {
    const ERASE_SIZE: usize = 4096;
    const WRITE_SIZE: usize = 4;
    async fn erase(&mut self, from: u32, to: u32) -> Result<(), Error> {
        self.1.as_flash_region(&mut self.0.borrow_mut())?.erase(from, to)
    }
    async fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Error> {
        self.1.as_flash_region(&mut self.0.borrow_mut())?.write(offset, data)
    }
}

pub struct Boot<'a> {
    download: Region<'a>,
    running: App,
    chip: [u8; 2],
    crc: u32,
}

// The image consists of a header, segments, a padded checksum and an appended SHA-256.
fn image(region: &mut FlashRegion<'_, '_>) -> Result<(u32, [u8; 2]), Error> {
    let mut hdr = [0; 112];
    region.read(0, &mut hdr)?;
    let name = hdr[80..112].split(|b| *b == 0).next().unwrap();
    if hdr[0] != 0xe9
        || !(1..=16).contains(&hdr[1])
        || hdr[23] != 1
        || hdr[32..36] != crate::ESP_APP_DESC.magic_word().to_le_bytes()
        || name != crate::ESP_APP_DESC.project_name().as_bytes()
    {
        return Err(Error::InvalidImage);
    }
    let mut end = 24;
    for _ in 0..hdr[1] {
        let mut segment = [0; 8];
        region.read(end, &mut segment)?;
        let len = u32::from_le_bytes(segment[4..].try_into().unwrap());
        if len as usize > region.capacity() || !len.is_multiple_of(4) {
            return Err(Error::InvalidImage);
        }
        end += 8 + len;
    }
    let len = (end + 1).next_multiple_of(16) + 32;
    if len as usize > region.capacity() {
        return Err(Error::InvalidImage);
    }
    Ok((len, [hdr[12], hdr[13]]))
}

pub fn partitions(flash: &Flash) -> Result<(Region<'_>, FlashDfuHandler<Region<'_>, Boot<'_>>), Error> {
    let mut dev = flash.borrow_mut();
    let mut buf = [0; PARTITION_TABLE_MAX_LEN];
    let pt = read_partition_table(&mut dev, &mut buf)?;
    let active = pt.booted_partition()?.ok_or(Error::Invalid)?;
    let (running, other) = match active.partition_type() {
        PartitionType::App(App::Ota0) => (App::Ota0, App::Ota1),
        PartitionType::App(App::Ota1) => (App::Ota1, App::Ota0),
        _ => return Err(Error::Invalid),
    };
    let slot = pt.find_partition(PartitionType::App(other))?.ok_or(Error::Invalid)?;
    let data = pt
        .iter()
        .find(|p| matches!(p.partition_type(), PartitionType::Data(_)) && p.label_as_str() == "rmk")
        .ok_or(Error::Invalid)?;
    let mut region = active.as_flash_region(&mut dev)?;
    let (len, chip) = image(&mut region)?;
    let mut crc = rmk::crc32::Crc32::new();
    let mut block = [0; 1024];
    for offset in (0..len).step_by(block.len()) {
        let size = block.len().min((len - offset) as usize);
        region.read(offset, &mut block[..size])?;
        crc.update(&block[..size]);
    }
    let download = Region(flash, slot);
    let boot = Boot {
        download,
        running,
        chip,
        crc: crc.finalize(),
    };
    Ok((Region(flash, data), FlashDfuHandler::new(download, boot)))
}

impl DfuBoot for Boot<'_> {
    fn running_crc(&self) -> u32 {
        self.crc
    }

    async fn confirm(&mut self) -> Result<(), ()> {
        let mut dev = self.download.0.borrow_mut();
        let mut buf = [0; PARTITION_TABLE_MAX_LEN];
        let mut updater = OtaUpdater::new(&mut dev, &mut buf).map_err(|_| ())?;
        if updater.selected_partition().map_err(|_| ())? == App::Factory && self.running == App::Ota0 {
            updater
                .ota_data()
                .map_err(|_| ())?
                .set_current_app_partition(self.running)
                .map_err(|_| ())?;
        }
        if updater.selected_partition().map_err(|_| ())? == self.running
            && matches!(
                updater.current_ota_state(),
                Ok(OtaImageState::New | OtaImageState::PendingVerify | OtaImageState::Undefined)
            )
        {
            updater.set_current_ota_state(OtaImageState::Valid).map_err(|_| ())?;
        }
        Ok(())
    }

    async fn activate(&mut self, _header: [u8; 8], len: u32) -> Result<(), ()> {
        let Region(flash, slot) = self.download;
        let mut dev = flash.borrow_mut();
        if image(&mut slot.as_flash_region(&mut dev).map_err(|_| ())?) != Ok((len, self.chip)) {
            return Err(());
        }
        slot.sha256(&mut dev).map_err(|_| ())?;
        let mut buf = [0; PARTITION_TABLE_MAX_LEN];
        let mut updater = OtaUpdater::new(&mut dev, &mut buf).map_err(|_| ())?;
        let (_, next) = updater.next_partition().map_err(|_| ())?;
        if PartitionType::App(next) != slot.partition_type() {
            return Err(());
        }
        updater.activate_next_partition().map_err(|_| ())?;
        updater.set_current_ota_state(OtaImageState::New).map_err(|_| ())
    }
}
