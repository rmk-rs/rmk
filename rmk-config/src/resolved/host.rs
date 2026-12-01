use crate::{SplitBoardConfig, SplitHostConfig, validate_unlock_keys};

/// Resolved host-tool configuration.
pub struct Host {
    pub vial_enabled: bool,
    pub rynk_enabled: bool,
    pub unlock_keys: Vec<[u8; 2]>,
    pub insecure: bool,
    pub write_requires_unlock: bool,
}

impl crate::KeyboardTomlConfig {
    /// Resolve host-tool configuration from TOML config.
    pub fn host(&self) -> Host {
        let mut host = self.top_level_host();
        if let Some(split) = &self.split
            && let Some(config) = &split.central.host
        {
            host.apply_side(&split.central, config, "[split.central.host]")
                .unwrap_or_else(|err| panic!("❌ Parse `keyboard.toml` error: {err}"));
        } else {
            validate_unlock_keys("[host]", &host.unlock_keys, self.layout.as_ref())
                .unwrap_or_else(|err| panic!("❌ Parse `keyboard.toml` error: {err}"));
        }
        host
    }

    /// Resolve the explicitly enabled USB update service of one peripheral.
    pub fn peripheral_host(&self, id: usize) -> Result<Option<Host>, String> {
        let board = self
            .split
            .as_ref()
            .and_then(|split| split.peripheral.get(id))
            .ok_or_else(|| format!("Missing split peripheral {id}"))?;
        let Some(config) = &board.host else {
            return Ok(None);
        };
        let mut host = self.top_level_host();
        if host.vial_enabled == host.rynk_enabled {
            return Err("[split.peripheral.host] requires exactly one of Vial or Rynk".into());
        }
        host.apply_side(board, config, "[split.peripheral.host]")?;
        Ok(Some(host))
    }

    fn top_level_host(&self) -> Host {
        let host = self.host.clone().unwrap_or_default();
        Host {
            vial_enabled: host.vial_enabled,
            rynk_enabled: host.rynk_enabled,
            unlock_keys: host.unlock_keys.unwrap_or_default(),
            insecure: host.insecure,
            write_requires_unlock: host.write_requires_unlock,
        }
    }
}

impl Host {
    fn apply_side(&mut self, board: &SplitBoardConfig, config: &SplitHostConfig, section: &str) -> Result<(), String> {
        validate_unlock_keys(section, &config.unlock_keys, None)?;
        if !config.insecure && config.unlock_keys.is_empty() {
            return Err(format!(
                "{section}.unlock_keys must not be empty unless insecure = true"
            ));
        }
        for [row, col] in &config.unlock_keys {
            if usize::from(*row) >= board.rows || usize::from(*col) >= board.cols {
                return Err(format!(
                    "{section}.unlock_keys ({row}, {col}) is outside the local matrix"
                ));
            }
            if matches!(board.matrix.matrix_type, crate::MatrixType::DirectPin)
                && board
                    .matrix
                    .direct_pins
                    .as_ref()
                    .and_then(|pins| pins.get(*row as usize))
                    .and_then(|row| row.get(*col as usize))
                    .is_none_or(|pin| pin == "_" || pin.eq_ignore_ascii_case("trns"))
            {
                return Err(format!("{section}.unlock_keys ({row}, {col}) has no physical pin"));
            }
        }
        // Host tools report positions in the shared keyboard layout.
        self.unlock_keys = config
            .unlock_keys
            .iter()
            .map(|[row, col]| {
                Ok([
                    u8::try_from(usize::from(*row) + board.row_offset)
                        .map_err(|_| format!("{section}: unlock row overflow"))?,
                    u8::try_from(usize::from(*col) + board.col_offset)
                        .map_err(|_| format!("{section}: unlock column overflow"))?,
                ])
            })
            .collect::<Result<_, String>>()?;
        self.insecure = config.insecure;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn split_unlock_policy_is_independent() {
        let mut config: crate::KeyboardTomlConfig = toml::from_str(include_str!(
            "../../../examples/use_config/nrf52840_ble_split/keyboard.toml"
        ))
        .unwrap();
        config.host.as_mut().unwrap().unlock_keys = Some(vec![[0, 3]]);
        let split = config.split.as_mut().unwrap();
        split.central.host.as_mut().unwrap().insecure = true;
        let central = config.host();
        let split = config.split.as_mut().unwrap();
        split.central.host.as_mut().unwrap().unlock_keys = vec![[2, 0]];
        let peripheral = config.peripheral_host(0).unwrap().unwrap();
        assert_eq!(central.unlock_keys, [[0, 0], [0, 1]]);
        assert_eq!(peripheral.unlock_keys, [[2, 2], [3, 2]]);
        assert!(central.insecure && !peripheral.insecure);
    }
}
