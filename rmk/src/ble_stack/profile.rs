//! Manage BLE profiles and bonding information

use core::cell::Cell;

use embassy_futures::select::{Either, select, select_array};
use embassy_sync::signal::Signal;
use embassy_sync::watch::Watch;
use rmk_types::connection::ConnectionType;
use trouble_host::BondInformation;
use trouble_host::prelude::*;

use crate::channel::{BLE_REPORT_CHANNEL, LED_SIGNAL};
use crate::event::{LedIndicatorEvent, publish_event};
use crate::state::{active_transport, current_profile, select_ble_profile, set_ble_bonded};
use crate::storage::schema::{CCCD_TABLE_SIZE, ProfileInfo, StorageKey};
use crate::storage::{read, store};

/// A fixed profile address that preserves the base address's random-address type bits.
pub(crate) fn profile_address(base: [u8; 6], profile: u8) -> [u8; 6] {
    let mut addr = base;
    addr[3] = addr[3].wrapping_add(profile);
    addr
}

/// Make `bond` the stack's only bond, dropping stale bonds left by a previous profile or an
/// unfinished pairing. Links that are already encrypted keep their session keys without it.
pub(crate) fn set_stack_bond<C: Controller, P: PacketPool>(stack: &Stack<'_, C, P>, bond: Option<BondInformation>) {
    // Each change queues a resolving-list rebuild, so leave a stack that already holds only `bond`.
    if stack.with_bond_information(|bonds| bonds == bond.as_slice()) {
        return;
    }
    // The stack can also hold keys from an unfinished pairing.
    while let Some(identity) = stack.with_bond_information(|bonds| bonds.first().map(|b| b.identity)) {
        if let Err(e) = stack.remove_bond_information(identity) {
            debug!("Remove bond info error: {:?}", e);
            break;
        }
    }
    if let Some(bond) = bond {
        debug!("Loading bond for peer {:?}", bond.identity);
        if let Err(e) = stack.add_bond_information(bond) {
            debug!("Add bond info error: {:?}", e);
        }
    }
}

/// Stored bonds for host or dongle profiles.
///
/// `PROFILES` sizes the cache to the role: [`TOTAL_BLE_PROFILES`](crate::TOTAL_BLE_PROFILES) for a
/// keyboard, a single profile for a dongle.
pub(crate) struct ProfileManager<const PROFILES: usize> {
    profiles: [Watch<crate::RawMutex, ProfileInfo, 1>; PROFILES],
    updated_active_profile: Signal<crate::RawMutex, ()>,
    /// The profile awaiting pairing, whose stored bond is hidden from `bond_info()`.
    pairing: Cell<Option<u8>>,
}

impl<const PROFILES: usize> ProfileManager<PROFILES> {
    /// Create an empty manager without loading persisted state from storage.
    // Kept synchronous and never inlined so callers can construct `Self` in-place
    // and await `restore()` via `poll_separately` without a `Poll<Self>` stack buffer.
    #[inline(never)]
    pub(crate) fn empty() -> Self {
        Self {
            profiles: [const { Watch::new() }; PROFILES],
            updated_active_profile: Signal::new(),
            pairing: Cell::new(None),
        }
    }

    /// Restore the stored bonds and selected profile from storage.
    pub(crate) async fn restore(&mut self) {
        for (profile, state) in self.profiles.iter_mut().enumerate() {
            *state = match read(StorageKey::bond_info(profile as u8)).await {
                Ok(Some(info)) if !info.removed => Watch::new_with(info),
                _ => Watch::new(),
            };
        }

        let selected = match read(StorageKey::active_ble_profile()).await {
            // A build with more profiles may have saved a profile this build lacks.
            Ok(Some(profile)) if (profile as usize) < PROFILES => {
                debug!("Loaded active profile: {}", profile);
                profile
            }
            _ => {
                debug!("Loaded default active profile",);
                0
            }
        };
        for profile in 0..PROFILES as u8 {
            set_ble_bonded(profile, self.bond_info(profile).is_some());
        }
        select_ble_profile(selected);
    }

    /// Create the manager and restore the stored bonds and selected profile from storage.
    pub(crate) async fn new() -> Self {
        let mut manager = Self::empty();
        manager.restore().await;
        manager
    }

    /// Read the live bond stored in `profile`; `None` while the profile pairs a new host.
    pub(crate) fn bond_info(&self, profile: u8) -> Option<ProfileInfo> {
        if self.is_pairing(profile) {
            return None;
        }
        self.profiles.get(profile as usize)?.try_get_and(|info| !info.removed)
    }

    /// Whether `profile` waits to pair a new host.
    pub(crate) fn is_pairing(&self, profile: u8) -> bool {
        self.pairing.get() == Some(profile)
    }

    /// Mark `profile` as awaiting pairing. `None` clears the currently marked profile's pairing state.
    pub(crate) fn set_pairing(&self, profile: Option<u8>) {
        for profile in [self.pairing.replace(profile), profile].into_iter().flatten() {
            set_ble_bonded(profile, self.bond_info(profile).is_some());
        }
    }

    /// Whether `identity` is the host of any profile's live bond.
    #[cfg(not(feature = "ext_adv"))]
    pub(crate) fn is_bonded(&self, identity: &Identity) -> bool {
        (0..PROFILES as u8).any(|profile| {
            self.bond_info(profile)
                .is_some_and(|bond| bond.info.identity.match_identity(identity))
        })
    }

    /// Set a profile's bond and initial CCCD state.
    pub(crate) fn set_bond(&self, info: ProfileInfo) {
        let Some(state) = self.profiles.get(info.profile as usize) else {
            return;
        };
        if state.try_get().as_ref() == Some(&info) {
            return;
        }
        // A new bond ends pairing on its profile.
        self.pairing
            .set(self.pairing.get().filter(|&profile| profile != info.profile));
        set_ble_bonded(info.profile, !info.removed);
        state.sender().send(info);
    }

    pub(crate) fn update_profile_cccd_table(
        &self,
        profile: u8,
        peer: &Identity,
        table: heapless::Vec<u8, CCCD_TABLE_SIZE>,
    ) {
        if let Some(state) = self.profiles.get(profile as usize) {
            state.sender().send_if_modified(|info| {
                if let Some(info) = info
                    && !info.removed
                    && info.info.identity.match_identity(peer)
                    && info.cccd_table != table
                {
                    info.cccd_table = table.clone();
                    return true;
                }
                false
            });
        }
    }

    /// One persistence receiver per profile, retained across connection changes.
    pub(crate) async fn run(&self) -> ! {
        let mut receivers = self
            .profiles
            .each_ref()
            .map(|state| state.receiver().expect("one profile saver"));
        loop {
            // Encode before awaiting so the selected `ProfileInfo` is dropped first.
            let write = match select(
                select_array(receivers.each_mut().map(|receiver| receiver.changed())),
                self.updated_active_profile.wait(),
            )
            .await
            {
                Either::First((info, _)) => {
                    futures::future::Either::Left(store(StorageKey::bond_info(info.profile), info))
                }
                Either::Second(()) => {
                    futures::future::Either::Right(store(StorageKey::active_ble_profile(), current_profile()))
                }
            };
            if write.await.is_err() {
                error!("Failed to save BLE profile");
            }
        }
    }

    /// Clear bonding information of the specified profile.
    pub(crate) fn clear_bond(&self, profile: u8) {
        if let Some(state) = self.profiles.get(profile as usize) {
            state.sender().send(ProfileInfo {
                profile,
                removed: true,
                ..Default::default()
            });
            set_ble_bonded(profile, false);
        }
    }

    /// Apply a selected profile outside the cancellable action wait.
    pub(crate) fn switch_profile(&self, profile: u8) {
        let usb_was_active = active_transport() == Some(ConnectionType::Usb);
        select_ble_profile(profile);
        // Reports and lock LEDs of the previous host must not reach the new one.
        BLE_REPORT_CHANNEL.clear();
        LED_SIGNAL.reset();
        if !usb_was_active || active_transport() != Some(ConnectionType::Usb) {
            publish_event(LedIndicatorEvent::new(Default::default()));
        }
        self.updated_active_profile.signal(());
        info!("Switched to BLE profile: {}", profile);
    }
}

#[cfg(test)]
mod tests {
    use super::{ProfileManager, profile_address};
    use crate::test_support::test_block_on;

    #[test]
    fn profile_addresses_are_stable_and_distinct() {
        let base = [1, 2, 3, 4, 5, 0xC6];
        assert_eq!(profile_address(base, 0), base);
        assert_eq!(profile_address(base, 2), [1, 2, 3, 6, 5, 0xC6]);
        for byte in [0, 0xFF] {
            let base = [1, 2, 3, byte, 5, 0xC6];
            for profile in 0..=crate::NUM_BLE_PROFILES as u8 {
                for other in 0..profile {
                    assert_ne!(profile_address(base, profile), profile_address(base, other));
                }
            }
        }
        assert_eq!(profile_address([1, 2, 3, 0xFF, 5, 0xC6], 1), [1, 2, 3, 0, 5, 0xC6]);
    }

    #[test]
    fn a_saved_profile_this_build_lacks_selects_the_first() {
        use embassy_futures::select::select;

        use crate::config::StorageConfig;
        use crate::core_traits::Runnable;
        use crate::storage::schema::StorageKey;
        use crate::storage::{Storage, async_flash_wrapper, store};
        use crate::test_support::{InMemoryFlash, clear_flash_channel, reset_connection_status};

        clear_flash_channel();
        reset_connection_status();
        test_block_on(async {
            let flash = async_flash_wrapper(InMemoryFlash::<16_384, 4_096, 1>::new());
            let mut storage = Box::pin(Storage::new(flash, &StorageConfig::default())).await;
            select(storage.run(), async {
                store(StorageKey::active_ble_profile(), 2).await.unwrap();
                ProfileManager::<2>::new().await;
            })
            .await;
        });
        assert_eq!(crate::state::current_profile(), 0);
    }
}
