use embassy_time::Duration;
use embedded_storage_async::nor_flash::NorFlash as AsyncNorFlash;
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::constants::MACRO_CHUNK_SIZE;
use rmk_types::sticky::STICKY_PROFILE_DEFAULT;

use super::key_groups::KeyGroupId;
use crate::config::BehaviorConfig;
use crate::config::behavior::{AutoMouseLayer, Combo};
use crate::keymap::KeymapData;
use crate::storage::schema::StorageKey;
use crate::storage::{Storage, print_storage_error};

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize, const NUM_TOUCHPAD: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>
{
    pub(crate) fn read_from_storage<'a, F: AsyncNorFlash>(
        &'a mut self,
        storage: &'a mut Storage<F>,
        behavior: &'a mut BehaviorConfig,
    ) -> impl core::future::Future<Output = Result<(), ()>> + 'a {
        storage.for_each_item(move |key, bytes| {
            match key {
                StorageKey::Keymap { layer, row, col } => {
                    let (l, r, c) = (layer as usize, row as usize, col as usize);
                    if l < NUM_LAYER && r < ROW && c < COL {
                        self.keymap[l][r][c] = StorageKey::keymap(layer, row, col).decode(bytes)?;
                    }
                }
                StorageKey::Encoder { layer, idx } => {
                    let (l, i) = (layer as usize, idx as usize);
                    if l < NUM_LAYER && i < NUM_ENCODER {
                        self.encoder_map[l][i] = StorageKey::encoder(layer, idx).decode(bytes)?;
                    }
                }
                StorageKey::DefaultLayer => behavior.default_layer = StorageKey::default_layer().decode(bytes)?,
                StorageKey::LayoutOption => self.layout_option = StorageKey::layout_option().decode(bytes)?,
                StorageKey::MacroChunk(idx) => {
                    if let Some(chunk) = self.macros.as_chunks_mut::<MACRO_CHUNK_SIZE>().0.get_mut(idx as usize) {
                        *chunk = StorageKey::macro_chunk(idx).decode(bytes)?;
                        self.macros_stored = true;
                    }
                }
                StorageKey::BehaviorConfig => {
                    let c = StorageKey::behavior_config().decode(bytes)?;
                    behavior.morse.prior_idle_time = Duration::from_millis(c.prior_idle_time as u64);
                    behavior.morse.default_profile = c.morse_default_profile;
                    behavior.combo.timeout = Duration::from_millis(c.combo_timeout as u64);
                    behavior.tap.tap_interval = c.tap_interval;
                    behavior.tap.tap_capslock_interval = c.tap_capslock_interval;
                }
                StorageKey::Combo(idx) => {
                    if let Some(slot) = behavior.combo.combos.get_mut(idx as usize) {
                        *slot = Some(Combo::new(StorageKey::combo(idx).decode(bytes)?));
                    }
                }
                StorageKey::Fork(idx) => {
                    let i = idx as usize;
                    if i < crate::MAX_FORKS
                        && let Some(slot) = behavior.fork.forks.get_mut(i)
                    {
                        *slot = StorageKey::fork(idx).decode(bytes)?;
                    }
                }
                StorageKey::Morse(idx) => {
                    let i = idx as usize;
                    if i < crate::MAX_MORSES
                        && let Some(slot) = behavior.morse.morses.get_mut(i)
                    {
                        *slot = StorageKey::morse(idx).decode(bytes)?;
                    }
                }
                StorageKey::AutoMouseLayer(idx) => {
                    let i = idx as usize;
                    if i < crate::MAX_AUTO_MOUSE_LAYERS
                        && let Some(slot) = behavior.auto_mouse_layer.get_mut(i)
                    {
                        let saved = StorageKey::auto_mouse_layer(idx).decode(bytes)?;
                        saved.update(slot);
                        let slot_idx = KeyGroupId::AutoMouse(i).index();
                        if !self.key_groups.store(slot_idx, &saved.deactivate_except) {
                            warn!("auto_mouse_layer: key group pool exhausted; custom deactivate_except items dropped");
                        }
                        self.key_groups_stored[slot_idx] = true;
                    }
                }
                StorageKey::StickyProfile(idx) => {
                    #[cfg(feature = "rynk")]
                    if let Some(slot) = behavior.sticky_key.get_mut(idx) {
                        let saved = StorageKey::sticky_profile(idx).decode(bytes)?;
                        slot.update_from(&saved);
                        let slot_idx = KeyGroupId::Sticky(idx).index();
                        if !self.key_groups.store(slot_idx, &saved.ignore) {
                            warn!("sticky_key: key group pool exhausted; stored custom ignore items dropped");
                        }
                        self.key_groups_stored[slot_idx] = true;
                    }
                    #[cfg(not(feature = "rynk"))]
                    if idx == STICKY_PROFILE_DEFAULT {
                        let saved = StorageKey::sticky_profile(idx).decode(bytes)?;
                        behavior.sticky_key.default_profile.update_from(&saved);
                    }
                }
                StorageKey::StorageConfig | StorageKey::ConnectionType | StorageKey::UserData(_) => {}
                #[cfg(all(feature = "_ble", feature = "split"))]
                StorageKey::PeerAddress(_) => {}
                #[cfg(feature = "_ble")]
                StorageKey::ActiveBleProfile | StorageKey::BondInfo(_) => {}
            }
            Ok(())
        })
    }

    /// Overwrite every item the layout owns with the compiled-in defaults, so a value a host
    /// wrote earlier stops shadowing what was flashed. Only `clear_layout` reaches here.
    pub(crate) async fn write_to_storage<F: AsyncNorFlash>(
        &mut self,
        storage: &mut Storage<F>,
        behavior: &BehaviorConfig,
    ) {
        let log_err = |res| {
            if let Err(e) = res {
                print_storage_error(e);
            }
        };
        log_err(storage.put(StorageKey::behavior_config(), &behavior.into()).await);
        log_err(storage.put(StorageKey::default_layer(), &behavior.default_layer).await);
        log_err(storage.put(StorageKey::layout_option(), &0).await);

        for (layer, layer_data) in self.keymap.iter().enumerate() {
            for (row, row_data) in layer_data.iter().enumerate() {
                for (col, action) in row_data.iter().enumerate() {
                    log_err(
                        storage
                            .put(StorageKey::keymap(layer as u8, row as u8, col as u8), action)
                            .await,
                    );
                }
            }
        }
        for (layer, layer_data) in self.encoder_map.iter().enumerate() {
            for (idx, action) in layer_data.iter().enumerate() {
                log_err(storage.put(StorageKey::encoder(layer as u8, idx as u8), action).await);
            }
        }
        // Write empty slots too, so a combo added over the host protocol is cleared.
        static EMPTY_COMBO: ComboConfig = ComboConfig::empty();
        for (idx, combo) in behavior.combo.combos.iter().enumerate() {
            let config = combo.as_ref().map_or(&EMPTY_COMBO, |Combo(c)| c);
            log_err(storage.put(StorageKey::combo(idx as u8), config).await);
        }
        for (idx, fork) in behavior.fork.forks.iter().take(crate::MAX_FORKS).enumerate() {
            log_err(storage.put(StorageKey::fork(idx as u8), fork).await);
        }
        for (idx, morse) in behavior.morse.morses.iter().take(crate::MAX_MORSES).enumerate() {
            log_err(storage.put(StorageKey::morse(idx as u8), morse).await);
        }
        for (idx, cfg) in behavior
            .auto_mouse_layer
            .iter()
            .take(crate::MAX_AUTO_MOUSE_LAYERS)
            .enumerate()
        {
            let config = AutoMouseLayer::from_config(cfg, cfg.deactivate_except.clone());
            log_err(storage.put(StorageKey::auto_mouse_layer(idx as u8), &config).await);
        }
        #[cfg(feature = "rynk")]
        let sticky_indices = (0..behavior.sticky_key.profiles.len() as u8).chain([STICKY_PROFILE_DEFAULT]);
        #[cfg(not(feature = "rynk"))]
        let sticky_indices = [STICKY_PROFILE_DEFAULT];
        for idx in sticky_indices {
            let cfg = behavior.sticky_key.profile(idx);
            let profile = cfg.to_sticky_profile(cfg.ignore.cloned().unwrap_or_default());
            log_err(storage.put(StorageKey::sticky_profile(idx), &profile).await);
        }
        // Write the whole buffer, so a macro written over the host protocol is reset to its
        // default or cleared.
        super::macros::encode_defaults(&mut self.macros, behavior.keyboard_macros);
        for (idx, bytes) in self.macros.as_chunks::<MACRO_CHUNK_SIZE>().0.iter().enumerate() {
            log_err(storage.put(StorageKey::macro_chunk(idx as u8), bytes).await);
        }
        // Every chunk is in flash now, so later saves write only the chunks that changed.
        self.macros_stored = true;
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::action::Action;
    use rmk_types::keycode::{HidKeyCode, KeyCode};
    use rmk_types::morse::{HOLD, Morse, MorseMode, MorsePattern, MorseProfile, TAP};

    use super::*;

    #[test]
    fn morse_round_trips_through_a_storage_value() {
        let key = |k| Action::Key(KeyCode::Hid(k));

        let vial = Morse::new_from_vial(
            key(HidKeyCode::A),
            key(HidKeyCode::B),
            key(HidKeyCode::C),
            key(HidKeyCode::D),
            MorseProfile::new(Some(true), Some(MorseMode::PermissiveHold), Some(190), Some(180)),
        );

        let mut partial = Morse::default();
        _ = partial.put(TAP, key(HidKeyCode::A));
        _ = partial.put(HOLD, key(HidKeyCode::B));

        let mut patterns = Morse {
            profile: MorseProfile::new(Some(false), Some(MorseMode::HoldOnOtherPress), Some(210), Some(220)),
            actions: heapless::LinearMap::default(),
        };
        for (pattern, k) in [
            (0b1_01, HidKeyCode::A),
            (0b1_1000, HidKeyCode::B),
            (0b1_1010, HidKeyCode::C),
        ] {
            patterns.actions.insert(MorsePattern::from_u16(pattern), key(k)).ok();
        }

        for morse in [vial, partial, patterns] {
            let mut buffer = [0u8; 64];
            let encoded = postcard::to_slice(&morse, &mut buffer).unwrap();
            let decoded = StorageKey::morse(0).decode(encoded).unwrap();
            assert_eq!(decoded.actions, morse.actions);
            assert_eq!(decoded.profile, morse.profile);
        }
    }

    #[test]
    fn auto_mouse_layer_round_trips_through_a_storage_value() {
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::key_position::KeyPos;

        let entry = AutoMouseLayer {
            device_id: Some(2),
            target_layer: 4,
            timeout_ms: 1200,
            threshold: 3,
            deactivate_on_key: true,
            deactivate_except: KeyGroup::from_array(
                BuiltinKeyGroup::MOUSE | BuiltinKeyGroup::LEFT_HAND,
                [
                    KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::LCtrl))),
                    KeyGroupItem::Pos(KeyPos { row: 2, col: 5 }),
                ],
            ),
            reset_timeout_on_key: true,
        };

        let mut buffer = [0u8; 64];
        let encoded = postcard::to_slice(&entry, &mut buffer).unwrap();
        let decoded = StorageKey::auto_mouse_layer(0).decode(encoded).unwrap();
        assert_eq!(decoded, entry);
    }
}
