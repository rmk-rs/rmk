use embassy_time::Duration;
use embedded_storage_async::nor_flash::NorFlash as AsyncNorFlash;
use rmk_types::combo::Combo as ComboConfig;
use rmk_types::constants::MACRO_CHUNK_SIZE;
#[cfg(feature = "rynk")]
use rmk_types::key_group::KeyGroup;
#[cfg(feature = "rynk")]
use rmk_types::sticky::STICKY_PROFILE_DEFAULT;

use super::key_groups::KeyGroupPool;
use crate::config::BehaviorConfig;
use crate::config::behavior::{AutoMouseLayer, Combo};
use crate::keymap::KeymapData;
use crate::storage::schema::{StorageItem, StorageKey, StorageValue};
use crate::storage::{Storage, print_storage_error};

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize, const NUM_TOUCHPAD: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>
{
    pub(crate) fn read_from_storage<'a, F: AsyncNorFlash>(
        &'a mut self,
        storage: &'a mut Storage<F>,
        behavior: &'a mut BehaviorConfig,
    ) -> impl core::future::Future<Output = Result<(), ()>> + 'a {
        storage.for_each_item(move |key, value| match (key, value) {
            (StorageKey::Keymap { layer, row, col }, StorageValue::KeyAction(action)) => {
                let layer = layer as usize;
                let row = row as usize;
                let col = col as usize;
                if layer < NUM_LAYER && row < ROW && col < COL {
                    self.keymap[layer][row][col] = action;
                }
            }
            (StorageKey::Encoder { layer, idx }, StorageValue::EncoderAction(action)) => {
                let idx = idx as usize;
                let layer = layer as usize;
                if layer < NUM_LAYER && idx < NUM_ENCODER {
                    self.encoder_map[layer][idx] = action;
                }
            }
            (StorageKey::DefaultLayer, StorageValue::DefaultLayer(layer)) => behavior.default_layer = layer,
            (StorageKey::LayoutOption, StorageValue::LayoutOption(option)) => self.layout_option = option,
            (StorageKey::MacroChunk(idx), StorageValue::MacroChunk(bytes)) => {
                if let Some(chunk) = self.macros.as_chunks_mut::<MACRO_CHUNK_SIZE>().0.get_mut(idx as usize) {
                    *chunk = bytes;
                    self.macros_stored = true;
                }
            }
            (StorageKey::BehaviorConfig, StorageValue::BehaviorConfig(c)) => {
                behavior.morse.prior_idle_time = Duration::from_millis(c.prior_idle_time as u64);
                behavior.morse.default_profile = c.morse_default_profile;
                behavior.combo.timeout = Duration::from_millis(c.combo_timeout as u64);
                #[cfg(feature = "vial")]
                {
                    behavior.sticky_key.default_profile.wait_timeout_ms = c.one_shot_timeout;
                }
                behavior.tap.tap_interval = c.tap_interval;
                behavior.tap.tap_capslock_interval = c.tap_capslock_interval;
            }
            (StorageKey::Combo(idx), StorageValue::Combo(config)) => {
                if let Some(slot) = behavior.combo.combos.get_mut(idx as usize) {
                    *slot = Some(Combo::new(config));
                }
            }
            (StorageKey::Fork(idx), StorageValue::Fork(fork)) => {
                if let Some(slot) = behavior.fork.forks.get_mut(idx as usize) {
                    *slot = fork;
                }
            }
            (StorageKey::Morse(idx), StorageValue::Morse(morse)) => {
                if let Some(slot) = behavior.morse.morses.get_mut(idx as usize) {
                    *slot = morse;
                }
            }
            (StorageKey::AutoMouseLayer(idx), StorageValue::AutoMouseLayer(saved)) => {
                let idx = idx as usize;
                if let Some(slot) = behavior.auto_mouse_layer.get_mut(idx) {
                    saved.update(slot);
                    let mut pool = KeyGroupPool::new(&mut self.key_group_pool);
                    if !pool.update(&mut self.auto_mouse_deactivate_except[idx], &saved.deactivate_except) {
                        warn!("auto_mouse_layer: key group pool exhausted; deactivate_except ignored");
                    }
                    self.auto_mouse_stored[idx] = true;
                }
            }
            #[cfg(feature = "rynk")]
            (StorageKey::StickyProfile(idx), StorageValue::StickyProfile(saved)) => {
                let target = if idx == STICKY_PROFILE_DEFAULT {
                    Some((
                        &mut behavior.sticky_key.default_profile,
                        &mut self.sticky_default_ignore,
                        &mut self.sticky_default_stored,
                    ))
                } else {
                    let idx = idx as usize;
                    behavior.sticky_key.profiles.get_mut(idx).map(|slot| {
                        (
                            slot,
                            &mut self.sticky_profile_ignores[idx],
                            &mut self.sticky_profiles_stored[idx],
                        )
                    })
                };
                if let Some((slot, handle, stored)) = target {
                    slot.update_from(&saved);
                    let mut pool = KeyGroupPool::new(&mut self.key_group_pool);
                    if !pool.update(handle, &saved.ignore) {
                        warn!("sticky_key: key group pool exhausted; custom ignore items dropped");
                        let _ = pool.update(handle, &KeyGroup::from_builtin(saved.ignore.builtin));
                    }
                    *stored = true;
                }
            }
            _ => {}
        })
    }

    /// Overwrite every item the layout owns with the compiled-in defaults, so a value a host
    /// wrote earlier stops shadowing what was flashed. Only `clear_layout` reaches here.
    pub(crate) async fn write_to_storage<F: AsyncNorFlash>(
        &mut self,
        storage: &mut Storage<F>,
        behavior: &BehaviorConfig,
    ) {
        let mut put = async |item| {
            if let Err(e) = storage.put(item).await {
                print_storage_error::<F>(e);
            }
        };
        put(StorageItem::BehaviorConfig(behavior.into())).await;
        put(StorageItem::DefaultLayer(0)).await;
        put(StorageItem::LayoutOption(0)).await;

        for (layer, layer_data) in self.keymap.iter().enumerate() {
            for (row, row_data) in layer_data.iter().enumerate() {
                for (col, action) in row_data.iter().enumerate() {
                    put(StorageItem::Keymap {
                        layer: layer as u8,
                        row: row as u8,
                        col: col as u8,
                        action: *action,
                    })
                    .await;
                }
            }
        }
        for (layer, layer_data) in self.encoder_map.iter().enumerate() {
            for (idx, action) in layer_data.iter().enumerate() {
                put(StorageItem::Encoder {
                    layer: layer as u8,
                    idx: idx as u8,
                    action: *action,
                })
                .await;
            }
        }
        // Write empty slots too, so a combo added over the host protocol is cleared.
        for (idx, combo) in behavior.combo.combos.iter().enumerate() {
            let config = combo.as_ref().map_or_else(ComboConfig::empty, |Combo(c)| c.clone());
            put(StorageItem::Combo { idx: idx as u8, config }).await;
        }
        for (idx, fork) in behavior.fork.forks.iter().enumerate() {
            put(StorageItem::Fork {
                idx: idx as u8,
                fork: *fork,
            })
            .await;
        }
        for (idx, morse) in behavior.morse.morses.iter().enumerate() {
            put(StorageItem::Morse {
                idx: idx as u8,
                morse: morse.clone(),
            })
            .await;
        }
        for (idx, cfg) in behavior.auto_mouse_layer.iter().enumerate() {
            put(StorageItem::AutoMouseLayer {
                idx: idx as u8,
                config: AutoMouseLayer::from_config(cfg, cfg.deactivate_except.clone()),
            })
            .await;
        }
        #[cfg(feature = "rynk")]
        {
            put(StorageItem::StickyProfile {
                idx: STICKY_PROFILE_DEFAULT,
                profile: behavior
                    .sticky_key
                    .default_profile
                    .to_sticky_profile(behavior.sticky_key.default_profile.ignore.cloned().unwrap_or_default()),
            })
            .await;
            for (idx, cfg) in behavior.sticky_key.profiles.iter().enumerate() {
                put(StorageItem::StickyProfile {
                    idx: idx as u8,
                    profile: cfg.to_sticky_profile(cfg.ignore.cloned().unwrap_or_default()),
                })
                .await;
            }
        }
        // Write the whole buffer, so a macro written over the host protocol is reset to its
        // default or cleared.
        super::macros::encode_defaults(&mut self.macros, behavior.keyboard_macros);
        for (idx, bytes) in self.macros.as_chunks::<MACRO_CHUNK_SIZE>().0.iter().enumerate() {
            put(StorageItem::MacroChunk {
                idx: idx as u8,
                bytes: *bytes,
            })
            .await;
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
    use sequential_storage::map::Value;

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
            let size = Value::serialize_into(&StorageValue::Morse(morse.clone()), &mut buffer).unwrap();
            let StorageValue::Morse(decoded) = StorageValue::deserialize_from(&buffer[..size]).unwrap().0 else {
                panic!("decoded as another variant");
            };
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
        let size = Value::serialize_into(&StorageValue::AutoMouseLayer(entry.clone()), &mut buffer).unwrap();
        let StorageValue::AutoMouseLayer(decoded) = StorageValue::deserialize_from(&buffer[..size]).unwrap().0 else {
            panic!("decoded as another variant");
        };
        assert_eq!(decoded, entry);
    }

    #[cfg(feature = "rynk")]
    #[test]
    fn sticky_profile_round_trips_through_a_storage_value() {
        use rmk_types::key_group::{BuiltinKeyGroup, KeyGroup, KeyGroupItem};
        use rmk_types::key_position::KeyPos;
        use rmk_types::sticky::{StickyOnKeyReleaseMode, StickyProfile, StickyReleaseConditions};

        let entry = StickyProfile {
            release_on: StickyReleaseConditions::new()
                .with_key(StickyOnKeyReleaseMode::BeforePress)
                .with_layer_change(true),
            ignore: KeyGroup::from_array(
                BuiltinKeyGroup::MODIFIER | BuiltinKeyGroup::LEFT_HAND,
                [
                    KeyGroupItem::Action(Action::Key(KeyCode::Hid(HidKeyCode::Tab))),
                    KeyGroupItem::Pos(KeyPos { row: 1, col: 4 }),
                ],
            ),
            wait_timeout_ms: 5000,
            hold_timeout_ms: 0,
        };

        let mut buffer = [0u8; 64];
        let size = Value::serialize_into(&StorageValue::StickyProfile(entry.clone()), &mut buffer).unwrap();
        let StorageValue::StickyProfile(decoded) = StorageValue::deserialize_from(&buffer[..size]).unwrap().0 else {
            panic!("decoded as another variant");
        };
        assert_eq!(decoded, entry);
    }
}
