/// Keyboard identity for USB descriptors and BLE advertising.
pub struct Identity {
    pub name: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub manufacturer: String,
    pub product_name: String,
    /// Optional device ID; omitted values use the hardware UID when available.
    pub serial_number: Option<String>,
}

impl crate::KeyboardTomlConfig {
    /// Resolve keyboard identity from TOML config.
    pub fn identity(&self) -> Result<Identity, String> {
        let keyboard = self
            .keyboard
            .as_ref()
            .ok_or_else(|| "keyboard.toml: [keyboard] section is required".to_string())?;
        Ok(Identity {
            name: keyboard.name.clone(),
            vendor_id: keyboard.vendor_id,
            product_id: keyboard.product_id,
            manufacturer: keyboard.manufacturer.clone().unwrap_or_else(|| "RMK".to_string()),
            product_name: keyboard
                .product_name
                .clone()
                .unwrap_or_else(|| "RMK Keyboard".to_string()),
            serial_number: keyboard.serial_number.clone(),
        })
    }

    /// Resolve the optional packed-BCD device version from TOML.
    pub fn device_version(&self) -> Result<Option<u16>, String> {
        let device_version = self
            .keyboard
            .as_ref()
            .and_then(|keyboard| keyboard.device_version.as_ref());
        match device_version {
            None => Ok(None),
            Some(toml::Value::Integer(version @ 0..=0x9999))
                if (0..16).step_by(4).all(|shift| (version >> shift) & 0xf <= 9) =>
            {
                Ok(Some(*version as u16))
            }
            Some(_) => Err("[keyboard].device_version must be a 16-bit packed-BCD integer".into()),
        }
    }
}
