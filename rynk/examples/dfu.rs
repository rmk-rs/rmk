//! Run `cargo run -p rynk --example dfu -- ble 1 peripheral.bin`.
//! Use `usb` for Rynk USB. Target 0 is local. Omit the file to read the running CRC32.
use std::error::Error;
use std::time::{Duration, Instant};

use embassy_futures::select::{Either, select};
use futures_util::stream::{self, StreamExt};
use rynk::rmk_types::protocol::rynk::{DFU_CHUNK_SIZE, DfuRequest};
use rynk::{Client, MAX_IN_FLIGHT, RynkDevice};
use rynk_ble::BleDevice;
use rynk_usb::UsbDevice;
use tokio::time::{sleep, timeout};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let link = args.next().ok_or("expected usb or ble")?;
    let target = args
        .next()
        .ok_or("expected target, 0 for local or 1..N for split")?
        .parse::<u8>()?;
    let image = args.next().map(std::fs::read).transpose()?;
    if args.next().is_some() {
        return Err("expected only one image".into());
    }
    let attempt = |image| timeout(Duration::from_secs(600), run(&link, target, image));
    let Some(image) = image.as_deref() else {
        println!("target {target} CRC32 {:08x}", attempt(None).await??);
        return Ok(());
    };
    if image.len() < 8 || image.len() % 4 != 0 || image.len() > u32::MAX as usize {
        return Err("expected a word-aligned application .bin".into());
    }
    let expected = rmk::crc32::crc32(image);
    let before = attempt(None).await??;
    if before == expected {
        return Err("image already running, use a different build to test an update".into());
    }
    println!("target {target} {before:08x} -> {expected:08x} ({} bytes)", image.len());
    let started = Instant::now();
    attempt(Some(image)).await??;
    println!(
        "committed in {:.1}s, waiting for the new image",
        started.elapsed().as_secs_f32()
    );
    timeout(Duration::from_secs(120), async {
        loop {
            sleep(Duration::from_secs(2)).await;
            if let Ok(Ok(actual)) = timeout(Duration::from_secs(12), run(&link, target, None)).await
                && actual == expected
            {
                break;
            }
        }
    })
    .await
    .map_err(|_| "could not verify the running image after reset")?;
    println!("verified target {target} CRC32 {expected:08x}");
    Ok(())
}

async fn run(link: &str, target: u8, image: Option<&[u8]>) -> Result<u32> {
    match link {
        "ble" => {
            connect(
                timeout(Duration::from_secs(10), BleDevice::discover()).await??,
                target,
                image,
            )
            .await
        }
        "usb" => connect(UsbDevice::discover().await?, target, image).await,
        _ => Err("expected usb or ble".into()),
    }
}

async fn connect<D: RynkDevice>(mut devices: Vec<D>, target: u8, image: Option<&[u8]>) -> Result<u32> {
    if devices.len() != 1 {
        return Err(format!("expected one connected Rynk keyboard, found {}", devices.len()).into());
    }
    let device = devices.pop().unwrap();
    let (client, mut driver) = timeout(Duration::from_secs(15), device.connect()).await??;
    match select(driver.run(&client), transfer(&client, target, image)).await {
        Either::First(err) => Err(err.into()),
        Either::Second(result) => result,
    }
}

async fn transfer(client: &Client, target: u8, image: Option<&[u8]>) -> Result<u32> {
    let Some(image) = image else {
        return Ok(timeout(Duration::from_secs(22), client.get_firmware_hash(target)).await??);
    };
    let lock = client.get_lock_status().await?;
    if lock.locked {
        if lock.key_positions.is_empty() {
            return Err("set host.unlock_keys in keyboard.toml".into());
        }
        println!("hold the host unlock keys {:?}", lock.key_positions);
        timeout(Duration::from_secs(30), async {
            while client.unlock_poll().await?.locked {
                sleep(Duration::from_millis(100)).await;
            }
            Ok::<_, rynk::RynkHostError>(())
        })
        .await??;
    }
    let result = download(client, target, image).await;
    // The central stays connected after updating a peripheral or cancelling.
    if lock.locked && (target != 0 || result.is_err()) {
        let relock = timeout(Duration::from_secs(5), client.lock()).await;
        if result.is_ok() {
            relock??;
        }
    }
    result
}

async fn download(client: &Client, target: u8, image: &[u8]) -> Result<u32> {
    if target != 0 {
        println!("for a BLE split link, hold the peripheral's local (0,0) key for the first block");
        sleep(Duration::from_secs(3)).await;
    }
    let step = |request| async move {
        Ok::<_, Box<dyn Error>>(timeout(Duration::from_secs(22), client.dfu(&request)).await??)
    };
    let len = image.len() as u32;
    let start = DfuRequest::Start {
        target,
        len,
        crc32: rmk::crc32::crc32(image),
    };
    match timeout(Duration::from_secs(22), client.dfu(&start)).await? {
        Err(rynk::RynkHostError::Rejected(rynk::rmk_types::protocol::rynk::RynkError::Locked)) => {
            println!("hold the DFU unlock keys now, retrying in 5s");
            sleep(Duration::from_secs(5)).await;
            step(start).await?;
        }
        result => {
            result?;
        }
    }
    // Keep the link busy during flash writes. The device still commits in order.
    let sending = Instant::now();
    let mut writes = stream::iter(image.chunks(DFU_CHUNK_SIZE).enumerate())
        .map(|(index, chunk)| async move {
            let offset = (index * DFU_CHUNK_SIZE) as u32;
            let data = heapless::Vec::from_slice(chunk).unwrap();
            let next = step(DfuRequest::Write { offset, data }).await?;
            if next != offset + chunk.len() as u32 {
                return Err("unexpected write offset".into());
            }
            Ok::<_, Box<dyn Error>>(next)
        })
        .buffered(MAX_IN_FLIGHT);
    while let Some(write) = writes.next().await {
        let offset = match write {
            Ok(offset) => offset,
            Err(err) => {
                drop(writes);
                let _ = step(DfuRequest::Abort).await;
                return Err(err);
            }
        };
        if offset.is_multiple_of(DFU_CHUNK_SIZE as u32 * 100) || offset == len {
            println!("{offset}/{len}");
        }
    }
    let accepted = sending.elapsed();
    if step(DfuRequest::Finish).await? != len {
        return Err("unexpected committed length".into());
    }
    let committed = sending.elapsed();
    println!(
        "data {:.3}s, finish {:.3}s, {:.0} B/s through commit",
        accepted.as_secs_f64(),
        (committed - accepted).as_secs_f64(),
        len as f64 / committed.as_secs_f64()
    );
    Ok(len)
}
