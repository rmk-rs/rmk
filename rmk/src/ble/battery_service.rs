use core::cell::Cell;
use core::sync::atomic::Ordering;

use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer, with_deadline};
use rmk_types::battery::{BatteryStatus, BleBatteryId};
use trouble_host::prelude::*;

use super::ble_server::Server;
use crate::core_traits::Runnable;
#[cfg(feature = "split")]
use crate::event::PeripheralBatteryEvent;
use crate::event::{BatteryStatusEvent, SubscribableEvent};
use crate::state::{LAST_ACTIVITY_TIMESTAMP, SLEEPING_STATE};

const PERIPHERAL_BATTERY_SERVICE_UUID: u128 = 0x061686b6_6a06_4d02_8a8f_c514225bbdb3;
const PERIPHERAL_BATTERY_LEVEL_UUID: u128 = 0xcd3259e5_a755_4bf0_9f36_690cddccdb51;

/// Battery services in handle order, starting with the central on every profile.
pub(super) struct BatteryServices {
    levels: [BatteryLevel; BatteryServices::CCCD_COUNT],
}

struct BatteryLevel {
    value: Characteristic<u8>,
    last_percent: Cell<Option<u8>>,
}

impl BatteryServices {
    pub(super) const CCCD_COUNT: usize = crate::BATTERY_BLE_DESCRIPTIONS.len();
    pub(super) const ATTRIBUTE_COUNT: usize = 7 * Self::CCCD_COUNT;

    pub(super) fn new<const MAX: usize>(table: &mut AttributeTable<'_, NoopRawMutex, MAX>) -> Self {
        let levels = crate::BATTERY_BLE_DESCRIPTIONS.map(|(battery_id, user_description)| {
            let mut service_uuid: Uuid = service::BATTERY.into();
            let mut characteristic_uuid: Uuid = characteristic::BATTERY_LEVEL.into();
            // For peripherals, use custom service & characteristic UUID
            if matches!(battery_id, BleBatteryId::Peripheral(_)) {
                service_uuid = PERIPHERAL_BATTERY_SERVICE_UUID.into();
                characteristic_uuid = PERIPHERAL_BATTERY_LEVEL_UUID.into();
            }
            let mut service = table.add_service(Service::new(service_uuid));
            let mut level = service
                .add_characteristic_small(
                    characteristic_uuid,
                    [CharacteristicProp::Read, CharacteristicProp::Notify],
                    0u8,
                )
                .read_permission(PermissionLevel::EncryptionRequired);

            // Service description bytes
            let [lo, hi] = match battery_id {
                BleBatteryId::Central => 0x0106u16.to_le_bytes(),
                BleBatteryId::Left => 0x010Du16.to_le_bytes(),
                BleBatteryId::Right => 0x010Eu16.to_le_bytes(),
                BleBatteryId::Peripheral(id) => (u16::from(id) + 1).to_le_bytes(),
            };
            level.add_descriptor_small(
                descriptors::CHARACTERISTIC_PRESENTATION_FORMAT,
                AttPermissions {
                    write: PermissionLevel::NotAllowed,
                    ..Default::default()
                },
                [0x04, 0, 0xAD, 0x27, 1, lo, hi], // uint8 percentage, Bluetooth SIG namespace
            );
            level.add_descriptor_ro(
                descriptors::CHARACTERISTIC_USER_DESCRIPTION,
                PermissionLevel::Allowed,
                user_description,
            );
            level.add_descriptor_ro(descriptors::VALID_RANGE, PermissionLevel::Allowed, &[0u8, 100]);
            BatteryLevel {
                value: level.build(),
                last_percent: Cell::new(None),
            }
        });
        Self { levels }
    }

    pub(super) fn by_cccd(&self, handle: u16) -> Option<usize> {
        self.levels
            .iter()
            .position(|battery| battery.value.cccd_handle == Some(handle))
    }

    /// Keep one readable value per battery, including while notifications are disabled.
    pub(super) async fn update_values<const MAX: usize>(&self, table: &AttributeTable<'_, NoopRawMutex, MAX>) {
        let update = |battery: &BatteryLevel, status| {
            if let BatteryStatus::Available { level: Some(level), .. } = status
                && battery.last_percent.get() != Some(level)
            {
                match table.set(&battery.value, &level) {
                    Ok(()) => battery.last_percent.set(Some(level)),
                    Err(e) => warn!("Failed to update battery handle {}: {:?}", battery.value.handle, e),
                }
            }
        };
        let central = async {
            let mut changes = BatteryStatusEvent::subscriber();
            update(&self.levels[0], crate::input_device::battery::current_battery_status());
            loop {
                update(&self.levels[0], changes.next_message_pure().await.0);
            }
        };
        #[cfg(feature = "split")]
        let central = embassy_futures::join::join(central, async {
            let ids = &crate::SPLIT_BATTERY_PERIPHERAL_IDS;
            if ids.is_empty() {
                return;
            }
            let mut changes = PeripheralBatteryEvent::subscriber();
            loop {
                for (battery, &id) in self.levels[1..].iter().zip(ids) {
                    if let Some(status) = crate::state::current_peripheral_battery_status(id) {
                        update(battery, status);
                    }
                }
                changes.next_message_pure().await;
                while changes.try_next_message_pure().is_some() {}
            }
        });
        central.await;
    }

    /// Send the configured split batteries' levels to this connection.
    #[cfg(feature = "split")]
    pub(super) async fn notify_peripherals<P: PacketPool>(&self, conn: &GattConnection<'_, '_, P>) {
        let ids = &crate::SPLIT_BATTERY_PERIPHERAL_IDS;
        if ids.is_empty() {
            return;
        }

        let mut activity = LAST_ACTIVITY_TIMESTAMP
            .receiver()
            .expect("battery activity receiver slots exhausted");
        let mut changes = PeripheralBatteryEvent::subscriber();
        // Wait for the GATT server to be ready before sending the initial levels.
        Timer::after_secs(2).await;

        let mut pending = [true; crate::SPLIT_BATTERY_PERIPHERAL_IDS.len()];
        let mut first = None;
        'batch: loop {
            wait_until_awake(&mut activity).await;
            let queued = core::iter::from_fn(|| changes.try_next_message());
            for result in first.take().into_iter().chain(queued) {
                match result {
                    embassy_sync::pubsub::WaitResult::Message(event) => {
                        if let Some(slot) = ids.iter().position(|&id| id == event.id) {
                            pending[slot] = true;
                        }
                    }
                    embassy_sync::pubsub::WaitResult::Lagged(_) => pending.fill(true),
                }
            }
            for ((battery, &id), dirty) in self.levels[1..].iter().zip(ids).zip(&mut pending) {
                if !*dirty {
                    continue;
                }
                // A previous send may have yielded to the sleep manager.
                if SLEEPING_STATE.load(Ordering::Acquire) {
                    continue 'batch;
                }
                *dirty = false;
                if let Some(BatteryStatus::Available { level: Some(level), .. }) =
                    crate::state::current_peripheral_battery_status(id)
                    && let Err(e) = battery.value.to_raw().notify_raw(conn, &[level], false).await
                {
                    error!("Failed to notify peripheral {} battery level: {:?}", id, e);
                }
            }
            first = Some(changes.next_message().await);
        }
    }
}

pub(crate) struct BleBatteryServer<'stack, 'server, 'conn, P: PacketPool> {
    /// Raw, so its notifications share the HID reports' `notify_raw` instance.
    battery_level: Characteristic<[u8]>,
    conn: &'conn GattConnection<'stack, 'server, P>,
    sub: <BatteryStatusEvent as SubscribableEvent>::Subscriber,
}

impl<'stack, 'server, 'conn, P: PacketPool> BleBatteryServer<'stack, 'server, 'conn, P> {
    pub(crate) fn new(server: &Server, conn: &'conn GattConnection<'stack, 'server, P>) -> Self {
        Self {
            battery_level: server.batteries.levels[0].value.to_raw(),
            conn,
            sub: BatteryStatusEvent::subscriber(),
        }
    }
}

impl<P: PacketPool> Runnable for BleBatteryServer<'_, '_, '_, P> {
    async fn run(&mut self) -> ! {
        let mut activity = LAST_ACTIVITY_TIMESTAMP
            .receiver()
            .expect("battery activity receiver slots exhausted");

        // Wait 2 seconds, ensure that gatt server has been started
        Timer::after_secs(2).await;

        // A sample received before the deadline stays pending through sleep.
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut status = crate::input_device::battery::current_battery_status();
        loop {
            if !matches!(status, BatteryStatus::Available { level: Some(_), .. }) {
                let Ok(event) = with_deadline(deadline, self.sub.next_message_pure()).await else {
                    break;
                };
                status = event.0;
                continue;
            }
            wait_until_awake(&mut activity).await;
            while let Some(newer) = self.sub.try_next_message_pure() {
                status = newer.0;
            }
            let BatteryStatus::Available { level: Some(level), .. } = status else {
                continue;
            };
            match self.battery_level.notify_raw(self.conn, &[level], false).await {
                Ok(()) => break,
                Err(e) => error!("Failed to notify initial battery level: {:?}", e),
            }
            let retry = Instant::now() + Duration::from_secs(2);
            if retry >= deadline {
                break;
            }
            Timer::at(retry).await;
        }

        // While idle, wait for activity or a retry while awake.
        loop {
            let mut status = self.sub.next_message_pure().await;
            let idle = activity
                .try_get()
                .is_none_or(|last| (Instant::now().as_secs() as u32).saturating_sub(last) >= 60);
            if idle {
                let awake_timeout = async {
                    let retry_secs = (2 * u64::from(crate::SPLIT_CENTRAL_SLEEP_TIMEOUT_SECONDS)).max(1800);
                    loop {
                        Timer::after_secs(retry_secs).await;
                        if !SLEEPING_STATE.load(Ordering::Acquire) {
                            break;
                        }
                    }
                };
                select(awake_timeout, activity.changed()).await;
            }
            wait_until_awake(&mut activity).await;
            while let Some(newer) = self.sub.try_next_message_pure() {
                status = newer;
            }
            if let BatteryStatus::Available { level: Some(level), .. } = status.0
                && let Err(e) = self.battery_level.notify_raw(self.conn, &[level], false).await
            {
                error!("Failed to notify battery level: {:?}", e);
            }
        }
    }
}

async fn wait_until_awake<M: embassy_sync::blocking_mutex::raw::RawMutex, const N: usize>(
    activity: &mut embassy_sync::watch::Receiver<'_, M, u32, N>,
) {
    while SLEEPING_STATE.load(Ordering::Acquire) {
        activity.changed().await;
    }
}

#[cfg(test)]
mod tests {
    use embassy_time::with_timeout;

    use super::*;

    #[test]
    fn battery_report_gate_waits_for_wake_even_with_pending_activity() {
        crate::test_support::test_block_on(async {
            let watch = embassy_sync::watch::Watch::<NoopRawMutex, u32, 2>::new();
            let mut receiver = watch.receiver().unwrap();
            watch.sender().send(1);
            SLEEPING_STATE.store(true, Ordering::Release);
            let blocked = with_timeout(Duration::from_millis(10), wait_until_awake(&mut receiver))
                .await
                .is_err();
            SLEEPING_STATE.store(false, Ordering::Release);
            assert!(blocked);
            with_timeout(Duration::from_millis(10), wait_until_awake(&mut receiver))
                .await
                .unwrap();
        });
    }
}
