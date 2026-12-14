#[cfg(feature = "_ble")]
use embassy_time::{Duration, Instant};

use super::Keyboard;
use crate::event::KeyboardEvent;
#[cfg(all(feature = "split", feature = "_ble"))]
use crate::event::{ClearPeerEvent, publish_event};

impl Keyboard<'_> {
    pub(super) async fn process_user(&mut self, id: u8, event: KeyboardEvent) {
        debug!("Processing user key id: {:?}, event: {:?}", id, event);

        #[cfg(feature = "_ble")]
        {
            use crate::NUM_BLE_PROFILES;
            use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
            use crate::keyboard::held_buffer::KeyState;
            if event.pressed {
                // Start the 5s hold gesture for any user key. `fire_user_hold` decides
                // which ids actually do something, so the id list lives in one place.
                // Input still queued came after this press, so it cancels the hold.
                if self.held_buffer.keys.iter().all(|k| k.state != KeyState::Queued) {
                    self.user_hold = Some((self.input_time + Duration::from_secs(5), id));
                }
                // Profile keys select on press, so a hold only has to start re-pairing.
                if id < NUM_BLE_PROFILES as u8 {
                    info!("Switch to profile: {}", id);
                    BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(id)).await;
                }
                #[cfg(feature = "dongle")]
                if id == NUM_BLE_PROFILES as u8 + 5 {
                    info!("Switch to dongle profile");
                    BLE_PROFILE_CHANNEL
                        .send(BleProfileAction::Switch(crate::channel::DONGLE_PROFILE))
                        .await;
                }
            } else {
                // A tap sends press and release back to back, so cancel what the press started.
                self.user_hold = None;
                // Other user keys are processed when released.
                if id == NUM_BLE_PROFILES as u8 {
                    // Next profile
                    BLE_PROFILE_CHANNEL.send(BleProfileAction::Next).await;
                } else if id == NUM_BLE_PROFILES as u8 + 1 {
                    // Previous profile
                    BLE_PROFILE_CHANNEL.send(BleProfileAction::Previous).await;
                } else if id == NUM_BLE_PROFILES as u8 + 2 {
                    // Clear bond on the profile selected when the BLE task applies it
                    BLE_PROFILE_CHANNEL.send(BleProfileAction::ClearBond(None)).await;
                } else if id == NUM_BLE_PROFILES as u8 + 3 {
                    // Toggle preferred transport (USB <-> BLE);
                    // only meaningful when both transports exist in this build.
                    #[cfg(not(feature = "_no_usb"))]
                    {
                        let new = crate::state::toggle_preferred_connection();
                        info!("Switching preferred transport to: {:?}", new);
                        #[cfg(feature = "storage")]
                        crate::storage::store_unchecked(crate::storage::schema::StorageItem::ConnectionType(new)).await;
                    }
                }
            }
        }
    }

    /// Run the gesture of a User key held for the full 5s; ids without one do nothing.
    /// Getting here means no key event arrived meanwhile, because any event cancels
    /// the hold.
    #[cfg(feature = "_ble")]
    pub(super) async fn fire_user_hold(&mut self) {
        use crate::NUM_BLE_PROFILES;
        use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

        let Some((_, id)) = self.user_hold.take_if(|(at, _)| *at <= Instant::now()) else {
            return;
        };

        // Keep the old bond until a replacement pairing succeeds.
        if id < NUM_BLE_PROFILES as u8 {
            info!("Profile key held: re-pairing profile {}", id);
            BLE_PROFILE_CHANNEL.send(BleProfileAction::Disconnect(id)).await;
        }
        #[cfg(feature = "split")]
        if id == NUM_BLE_PROFILES as u8 + 4 {
            info!("Clear peer");
            publish_event(ClearPeerEvent);
        }
        #[cfg(feature = "dongle")]
        if id == NUM_BLE_PROFILES as u8 + 5 {
            use crate::channel::DONGLE_PROFILE;
            info!("Dongle key held: re-pairing dongle profile");
            BLE_PROFILE_CHANNEL
                .send(BleProfileAction::Disconnect(DONGLE_PROFILE))
                .await;
        }
    }
}
