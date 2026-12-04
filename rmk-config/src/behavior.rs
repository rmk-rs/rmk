use crate::BehaviorConfig;

impl crate::KeyboardTomlConfig {
    pub(crate) fn get_behavior_config(&self) -> Result<BehaviorConfig, String> {
        let num_layers = self.num_layers();
        match self.behavior.clone() {
            Some(behavior) => {
                if let Some(tri_layer) = &behavior.tri_layer {
                    if tri_layer.upper >= num_layers {
                        return Err("keyboard.toml: Tri layer upper is larger than [keymap].layers".to_string());
                    } else if tri_layer.lower >= num_layers {
                        return Err("keyboard.toml: Tri layer lower is larger than [keymap].layers".to_string());
                    } else if tri_layer.adjust >= num_layers {
                        return Err("keyboard.toml: Tri layer adjust is larger than [keymap].layers".to_string());
                    }
                }
                if let Some(combo) = &behavior.combo {
                    if combo.combos.len() > self.rmk.max_combos {
                        return Err(
                            "keyboard.toml: number of combos is greater than max_combos configured under [rmk] section"
                                .to_string(),
                        );
                    }
                    for (i, c) in combo.combos.iter().enumerate() {
                        if c.actions.len() > self.rmk.max_combo_keys {
                            return Err(format!(
                                "keyboard.toml: number of keys in combo #{} is greater than max_combo_keys configured under [rmk] section",
                                i
                            ));
                        }
                        if let Some(layer) = c.layer
                            && layer >= num_layers
                        {
                            return Err(format!(
                                "keyboard.toml: layer in combo #{} is greater than [keymap].layers",
                                i
                            ));
                        }
                    }
                }
                if let Some(fork) = &behavior.fork {
                    let count: usize = fork.forks.iter().map(|f| f.trigger.keys().len()).sum();
                    if count > self.rmk.max_forks {
                        return Err(
                            "keyboard.toml: number of forks is greater than max_forks configured under [rmk] section"
                                .to_string(),
                        );
                    }
                    for (i, f) in fork.forks.iter().enumerate() {
                        if f.trigger.keys().is_empty() {
                            return Err(format!("keyboard.toml: trigger list in fork #{i} is empty"));
                        }
                        let Some(layers) = &f.layers else { continue };
                        if layers.is_empty() {
                            return Err(format!("keyboard.toml: layers list in fork #{i} is empty"));
                        }
                        if layers.iter().any(|&l| l >= num_layers.min(32)) {
                            return Err(format!(
                                "keyboard.toml: layer in fork #{i} must be below [keymap].layers and 32"
                            ));
                        }
                    }
                }
                if let Some(entries) = &behavior.auto_mouse_layer {
                    let max_auto_mouse_layers = self
                        .rmk
                        .max_auto_mouse_layers
                        .unwrap_or(crate::resolved::behavior::DEFAULT_MAX_AUTO_MOUSE_LAYERS);
                    if entries.len() > max_auto_mouse_layers {
                        return Err(format!(
                            "keyboard.toml: number of [[behavior.auto_mouse_layer]] entries ({}) exceeds max_auto_mouse_layers ({}) configured under [rmk] section",
                            entries.len(),
                            max_auto_mouse_layers
                        ));
                    }
                    let mut seen_device_ids: Vec<Option<u8>> = Vec::new();
                    let mut pool_used = 0usize;
                    for entry in entries {
                        if entry.target_layer >= num_layers {
                            return Err(format!(
                                "keyboard.toml: [[behavior.auto_mouse_layer]].target_layer must be a valid layer index (< [keymap].layers = {}), got {}",
                                num_layers, entry.target_layer
                            ));
                        }
                        if entry.threshold == Some(0) {
                            return Err(
                                "keyboard.toml: [[behavior.auto_mouse_layer]].threshold must be at least 1".to_string(),
                            );
                        }
                        if let Some(timeout) = &entry.timeout {
                            let timeout_ms = timeout.0;
                            if timeout_ms == 0 {
                                return Err(
                                    "keyboard.toml: [[behavior.auto_mouse_layer]].timeout must be at least 1ms"
                                        .to_string(),
                                );
                            }
                            if timeout_ms > u32::MAX as u64 {
                                return Err(format!(
                                    "keyboard.toml: [[behavior.auto_mouse_layer]].timeout must be <= {}ms (~49 days), got {}ms",
                                    u32::MAX,
                                    timeout_ms
                                ));
                            }
                        }
                        if (entry.deactivate_on_key == Some(true) || entry.reset_timeout_on_key == Some(true))
                            && self.event.action.subs == 0
                        {
                            return Err(
                                "keyboard.toml: [[behavior.auto_mouse_layer]].deactivate_on_key / reset_timeout_on_key require [event.action] subs to be at least 1".to_string(),
                            );
                        }
                        if let Some(items) = &entry.deactivate_except {
                            let mut custom_count = 0usize;
                            for item in items {
                                if crate::resolved::behavior::parse_builtin_key_group(item).is_some() {
                                    continue;
                                }
                                if item.trim().starts_with('(') {
                                    let Some((row, col)) = crate::resolved::behavior::parse_key_pos(item) else {
                                        return Err(format!(
                                            "keyboard.toml: invalid matrix position `{item}` in [[behavior.auto_mouse_layer]].deactivate_except (expected `(row, col)`)"
                                        ));
                                    };
                                    if let Some(layout) = &self.layout
                                        && (row >= layout.rows || col >= layout.cols)
                                    {
                                        return Err(format!(
                                            "keyboard.toml: [[behavior.auto_mouse_layer]].deactivate_except position ({row}, {col}) is outside the {}x{} matrix",
                                            layout.rows, layout.cols
                                        ));
                                    }
                                }
                                custom_count += 1;
                            }
                            if custom_count > self.rmk.max_key_group_items {
                                return Err(format!(
                                    "keyboard.toml: [[behavior.auto_mouse_layer]].deactivate_except has {custom_count} custom items, exceeding [rmk] max_key_group_items ({})",
                                    self.rmk.max_key_group_items
                                ));
                            }
                            // A non-empty group also takes one terminator entry in the shared pool.
                            if custom_count > 0 {
                                pool_used += custom_count + 1;
                            }
                        }
                        if seen_device_ids.contains(&entry.device_id) {
                            return Err(match entry.device_id {
                                Some(id) => format!(
                                    "keyboard.toml: duplicate [[behavior.auto_mouse_layer]] entries for device_id = {id}"
                                ),
                                None => "keyboard.toml: multiple [[behavior.auto_mouse_layer]] entries without device_id; only one fallback is allowed".to_string(),
                            });
                        }
                        seen_device_ids.push(entry.device_id);
                    }
                    if let Some(pool_size) = self.rmk.key_group_pool_size
                        && pool_used > pool_size
                    {
                        return Err(format!(
                            "keyboard.toml: [[behavior.auto_mouse_layer]].deactivate_except lists need {pool_used} key group pool entries (custom items plus one per non-empty list), exceeding [rmk] key_group_pool_size ({pool_size})"
                        ));
                    }
                }
                if let Some(morse) = &behavior.morse
                    && let Some(morses) = &morse.morses
                    && morses.len() > self.rmk.max_morses
                {
                    return Err(
                        "keyboard.toml: number of morses is greater than max_morses configured under [rmk] section"
                            .to_string(),
                    );
                }
                // Default macros are checked by the const assert the codegen emits.
                Ok(behavior)
            }
            None => Ok(BehaviorConfig::default()),
        }
    }
}
