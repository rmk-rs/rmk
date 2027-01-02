#[cfg(feature = "_ble")]
use embassy_time::{Duration, Instant};

use super::Keyboard;
use crate::event::KeyboardEvent;
#[cfg(all(feature = "split", feature = "_ble"))]
use crate::event::{ClearPeerEvent, publish_event};

/// Pending User-key hold gesture, or the latest received input time while idle.
#[cfg(feature = "_ble")]
#[derive(Clone, Copy)]
pub(super) enum UserHold {
    /// No hold armed; tracks when the latest key event arrived so a queued press can tell
    /// whether newer input already cancelled its hold.
    Idle(Instant),
    /// Armed hold gesture with its trigger deadline and user key id.
    Pending(Instant, u8),
}

impl Keyboard<'_> {
    pub(super) async fn process_user(&mut self, id: u8, event: KeyboardEvent) {
        debug!("Processing user key id: {:?}, event: {:?}", id, event);

        #[cfg(feature = "_ble")]
        {
            use crate::NUM_BLE_PROFILES;
            use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
            let mut profile_action = None;
            if event.pressed {
                // Start the 5s hold gesture for any user key. `fire_user_hold` decides
                // which ids actually do something, so the id list lives in one place.
                // Input that arrived after this press, while it was queued, cancels the hold.
                if matches!(self.user_hold, UserHold::Idle(last) if last <= self.input_time)
                    && !self.held_buffer.keys.iter().any(|k| k.state.is_pending())
                {
                    self.user_hold = UserHold::Pending(self.input_time + Duration::from_secs(5), id);
                }
                // Profile keys select on press, so a hold only has to start re-pairing.
                if id < NUM_BLE_PROFILES as u8 {
                    info!("Switch to profile: {}", id);
                    profile_action = Some(BleProfileAction::Switch(id));
                }
                #[cfg(feature = "dongle")]
                if id == NUM_BLE_PROFILES as u8 + 5 {
                    info!("Switch to dongle profile");
                    profile_action = Some(BleProfileAction::Switch(crate::channel::DONGLE_PROFILE));
                }
            } else {
                // A tap sends press and release back to back, so cancel what the press started.
                if matches!(self.user_hold, UserHold::Pending(..)) {
                    self.user_hold = UserHold::Idle(self.input_time);
                }
                // Other user keys are processed when released.
                if id == NUM_BLE_PROFILES as u8 {
                    profile_action = Some(BleProfileAction::Next);
                } else if id == NUM_BLE_PROFILES as u8 + 1 {
                    profile_action = Some(BleProfileAction::Previous);
                } else if id == NUM_BLE_PROFILES as u8 + 2 {
                    // Clear bond on the profile selected when the BLE task applies it
                    profile_action = Some(BleProfileAction::ClearBond(None));
                } else if id == NUM_BLE_PROFILES as u8 + 3 {
                    // Toggle preferred transport (USB <-> BLE);
                    // only meaningful when both transports exist in this build.
                    #[cfg(not(feature = "_no_usb"))]
                    {
                        let new = crate::state::toggle_preferred_connection();
                        info!("Switching preferred transport to: {:?}", new);
                        #[cfg(feature = "storage")]
                        crate::storage::store_unchecked(crate::storage::schema::StorageKey::connection_type(), &new)
                            .await;
                    }
                }
            }
            if let Some(action) = profile_action {
                BLE_PROFILE_CHANNEL.send(action).await;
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

        let UserHold::Pending(at, id) = self.user_hold else {
            return;
        };
        let now = Instant::now();
        if at > now {
            return;
        }
        self.user_hold = UserHold::Idle(now);

        // Keep the old bond until a replacement pairing succeeds.
        let mut disconnect = None;
        if id < NUM_BLE_PROFILES as u8 {
            info!("Profile key held: re-pairing profile {}", id);
            disconnect = Some(id);
        }
        #[cfg(feature = "split")]
        if id == NUM_BLE_PROFILES as u8 + 4 {
            info!("Clear peer");
            publish_event(ClearPeerEvent);
        }
        #[cfg(feature = "dongle")]
        if id == NUM_BLE_PROFILES as u8 + 5 {
            info!("Dongle key held: re-pairing dongle profile");
            disconnect = Some(crate::channel::DONGLE_PROFILE);
        }
        if let Some(profile) = disconnect {
            BLE_PROFILE_CHANNEL.send(BleProfileAction::Disconnect(profile)).await;
        }
    }
}
