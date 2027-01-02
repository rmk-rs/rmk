use crate::{
    InputDeviceConfig, KeyboardTomlConfig, LayoutTomlConfig, MatrixConfig, MatrixType, SplitConfig, SplitConnection,
};

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum BoardConfig {
    Split(SplitConfig),
    UniBody(UniBodyConfig),
}

#[derive(Clone, Debug, Default)]
pub struct UniBodyConfig {
    pub matrix: MatrixConfig,
    pub input_device: InputDeviceConfig,
}

impl Default for BoardConfig {
    fn default() -> Self {
        BoardConfig::UniBody(UniBodyConfig::default())
    }
}

impl BoardConfig {
    pub(crate) fn validate_pointing_ids(&self) -> Result<(), String> {
        let devices: Vec<_> = match self {
            Self::UniBody(board) => vec![&board.input_device],
            Self::Split(split) => std::iter::once(&split.central)
                .chain(&split.peripheral)
                .filter_map(|board| board.input_device.as_ref())
                .collect(),
        };
        let mut used = std::collections::HashSet::new();
        for device in devices {
            let ids = device
                .pmw3610
                .iter()
                .flatten()
                .map(|d| d.id.unwrap_or(0))
                .chain(device.pmw33xx.iter().flatten().map(|d| d.id.unwrap_or(0)))
                .chain(device.iqs5xx.iter().flatten().map(|d| d.id.unwrap_or(0)))
                .chain(
                    device
                        .joystick
                        .iter()
                        .flatten()
                        .enumerate()
                        .map(|(i, d)| d.device_id(i)),
                );
            for id in ids {
                if !used.insert(id) {
                    return Err(format!("Duplicate pointing device id {id}; set unique ids"));
                }
            }
        }
        Ok(())
    }

    /// Get number of peripherals
    pub fn get_num_peripheral(&self) -> usize {
        match self {
            BoardConfig::Split(split_config) => split_config.peripheral.len(),
            BoardConfig::UniBody(_) => 0,
        }
    }
    /// Get the number of encoders for each board
    ///
    /// - If the board is the unibody board, the returned vector has only one element.
    /// - If the board is the split board, the number of elements is the number of peripherals + 1 (central),
    ///   where the first element is the number of encoders on the central.
    pub fn get_num_encoder(&self) -> Vec<usize> {
        match self {
            BoardConfig::Split(split) => std::iter::once(&split.central)
                .chain(&split.peripheral)
                .map(|board| {
                    board
                        .input_device
                        .as_ref()
                        .and_then(|device| device.encoder.as_ref())
                        .map_or(0, Vec::len)
                })
                .collect(),
            BoardConfig::UniBody(board) => vec![board.input_device.encoder.as_ref().map_or(0, Vec::len)],
        }
    }
}

impl KeyboardTomlConfig {
    /// Board-wide encoder count, without resolving the board.
    ///
    /// Split halves declare their own encoders; every other shape — unibody, or a
    /// hardware-less config such as a simulator scenario — uses the top-level
    /// `[input_device]`.
    pub(crate) fn total_encoders(&self) -> usize {
        let count =
            |device: &Option<InputDeviceConfig>| device.as_ref().and_then(|d| d.encoder.as_ref()).map_or(0, Vec::len);
        match &self.split {
            Some(split) => {
                count(&split.central.input_device)
                    + split.peripheral.iter().map(|p| count(&p.input_device)).sum::<usize>()
            }
            None => count(&self.input_device),
        }
    }
}

/// Check what `matrix_type = "ppi"` needs: the nRF52840, a col2row matrix, a debounce of at least 1 ms, and
/// distinct channels of each kind in range.
fn validate_ppi(matrix: &MatrixConfig, chip: &str, debounce_time: u16, ctx: &str) -> Result<(), String> {
    if !matches!(matrix.matrix_type, MatrixType::Ppi) {
        return match matrix.ppi {
            Some(_) => Err(format!(
                "keyboard.toml: {ctx} sets `ppi`, which is only valid with `matrix_type = \"ppi\"`"
            )),
            None => Ok(()),
        };
    }
    if chip != "nrf52840" {
        return Err(format!(
            "keyboard.toml: {ctx} sets `matrix_type = \"ppi\"`, which supports only the nRF52840, not {chip}"
        ));
    }
    if matrix.row2col {
        return Err(format!(
            "keyboard.toml: {ctx} sets `matrix_type = \"ppi\"`, which supports only col2row matrices"
        ));
    }
    // With no debounce, a debouncing key's watch would end as soon as it armed the hardware.
    if debounce_time < 1 {
        return Err(format!(
            "keyboard.toml: {ctx} sets `matrix_type = \"ppi\"`, which needs [rmk] debounce_time of at least 1 ms"
        ));
    }
    let Some(ppi) = &matrix.ppi else { return Ok(()) };
    for (name, ids, count, max) in [
        ("ppi_channels", &ppi.ppi_channels, 13, 16),
        ("ppi_groups", &ppi.ppi_groups, 3, 5),
        ("gpiote_channels", &ppi.gpiote_channels, 3, 7),
    ] {
        if ids.len() != count {
            return Err(format!(
                "keyboard.toml: {ctx} `ppi.{name}` must list exactly {count} channels, got {}",
                ids.len()
            ));
        }
        for (i, id) in ids.iter().enumerate() {
            if *id > max {
                return Err(format!(
                    "keyboard.toml: {ctx} `ppi.{name}` channel {id} is out of range (valid: 0–{max})"
                ));
            }
            if ids[..i].contains(id) {
                return Err(format!("keyboard.toml: {ctx} `ppi.{name}` lists channel {id} twice"));
            }
        }
    }
    Ok(())
}

/// Check a matrix's pin counts against its declared `rows`/`cols`. `row2col` only flips
/// scan direction (In/Out pins), never the pin-list lengths, so there is no swap here.
fn validate_matrix_dims(matrix: &MatrixConfig, rows: usize, cols: usize, ctx: &str) -> Result<(), String> {
    match matrix.matrix_type {
        MatrixType::Normal | MatrixType::Ppi => {
            let row_pins = matrix.row_pins.as_ref().map_or(0, |v| v.len());
            let col_pins = matrix.col_pins.as_ref().map_or(0, |v| v.len());
            if row_pins != rows {
                return Err(format!(
                    "keyboard.toml: {ctx} has {row_pins} row_pins but rows = {rows}"
                ));
            }
            if col_pins != cols {
                return Err(format!(
                    "keyboard.toml: {ctx} has {col_pins} col_pins but cols = {cols}"
                ));
            }
        }
        MatrixType::DirectPin => {
            let direct = matrix.direct_pins.as_ref();
            let n_rows = direct.map_or(0, |v| v.len());
            if n_rows != rows {
                return Err(format!(
                    "keyboard.toml: {ctx} direct_pins has {n_rows} rows but rows = {rows}"
                ));
            }
            if let Some(direct) = direct {
                for (r, row) in direct.iter().enumerate() {
                    if row.len() != cols {
                        return Err(format!(
                            "keyboard.toml: {ctx} direct_pins row {r} has {} pins but cols = {cols}",
                            row.len()
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Split invariants that per-board dimension checks don't cover: the transport
/// fields must be consistent with `split.connection`, and every board's region
/// of the unified matrix must fit `[layout]` without overlapping another board.
fn validate_split_config(split: &SplitConfig, layout: Option<&LayoutTomlConfig>) -> Result<(), String> {
    let boards = || {
        std::iter::once((&split.central, "[split.central]".to_string())).chain(
            split
                .peripheral
                .iter()
                .enumerate()
                .map(|(i, p)| (p, format!("[[split.peripheral]] #{i}"))),
        )
    };

    match split.connection {
        SplitConnection::Serial => {
            for (board, ctx) in boards() {
                if board.ble_addr.is_some() {
                    return Err(format!(
                        "keyboard.toml: {ctx} sets `ble_addr`, but split.connection = \"serial\""
                    ));
                }
            }
            let central_ports = split.central.serial.as_ref().map_or(0, |s| s.len());
            if central_ports < split.peripheral.len() {
                return Err(format!(
                    "keyboard.toml: [split.central] defines {central_ports} serial port(s) for {} peripheral(s) — one port per peripheral is required, in peripheral order",
                    split.peripheral.len()
                ));
            }
            for (i, peri) in split.peripheral.iter().enumerate() {
                let n = peri.serial.as_ref().map_or(0, |s| s.len());
                if n != 1 {
                    return Err(format!(
                        "keyboard.toml: [[split.peripheral]] #{i} must define exactly 1 serial port, got {n}"
                    ));
                }
            }
        }
        SplitConnection::Ble => {
            for (board, ctx) in boards() {
                if board.serial.is_some() {
                    return Err(format!(
                        "keyboard.toml: {ctx} sets `serial`, but split.connection = \"ble\""
                    ));
                }
            }
        }
    }

    let regions: Vec<_> = boards()
        .map(|(board, ctx)| {
            let rows = board.row_offset..board.row_offset.saturating_add(board.rows);
            let cols = board.col_offset..board.col_offset.saturating_add(board.cols);
            ([rows, cols], ctx)
        })
        .collect();
    if let Some(layout) = layout {
        let (rows, cols) = (layout.rows as usize, layout.cols as usize);
        for ([board_rows, board_cols], ctx) in &regions {
            if board_rows.end > rows || board_cols.end > cols {
                return Err(format!(
                    "keyboard.toml: {ctx} occupies rows {board_rows:?}, cols {board_cols:?}, which exceeds [layout] ({rows} rows x {cols} cols)"
                ));
            }
        }
    }
    for (i, (region, ctx)) in regions.iter().enumerate() {
        for (other, other_ctx) in &regions[i + 1..] {
            if region
                .iter()
                .zip(other)
                .all(|(a, b)| a.start < b.end && b.start < a.end)
            {
                return Err(format!(
                    "keyboard.toml: {ctx} and {other_ctx} overlap in the unified matrix — adjust row_offset/col_offset"
                ));
            }
        }
    }
    Ok(())
}

impl KeyboardTomlConfig {
    pub(crate) fn get_board_config(&self) -> Result<BoardConfig, String> {
        let matrix = self.matrix.clone();
        let split = self.split.clone();
        let input_device = self.input_device.clone();
        let chip = self.get_chip_model()?.chip;
        let debounce_time = self.rmk.debounce_time;
        match (matrix, split) {
            (None, Some(s)) => {
                validate_split_config(&s, self.layout.as_ref())?;
                validate_ppi(&s.central.matrix, &chip, debounce_time, "[split.central]")?;
                validate_matrix_dims(&s.central.matrix, s.central.rows, s.central.cols, "[split.central]")?;
                for (i, peri) in s.peripheral.iter().enumerate() {
                    let ctx = format!("[[split.peripheral]] #{i}");
                    validate_ppi(&peri.matrix, &chip, debounce_time, &ctx)?;
                    validate_matrix_dims(&peri.matrix, peri.rows, peri.cols, &ctx)?;
                }
                Ok(BoardConfig::Split(s))
            },
            (Some(m), None) => {
                match m.matrix_type {
                    MatrixType::Normal | MatrixType::Ppi => {
                        if m.row_pins.is_none() || m.col_pins.is_none() {
                            return Err("`row_pins` and `col_pins` are required for normal and ppi matrices".to_string());
                        }
                    },
                    MatrixType::DirectPin => {
                        if m.direct_pins.is_none() {
                            return Err("`direct_pins` is required for direct pin matrix".to_string());
                        }
                    },
                }
                validate_ppi(&m, &chip, debounce_time, "[matrix]")?;
                if let Some(layout) = &self.layout {
                    validate_matrix_dims(&m, layout.rows as usize, layout.cols as usize, "[matrix]")?;
                }
                // Top-level input_device applies only to unibody configs.
                Ok(BoardConfig::UniBody(UniBodyConfig{matrix: m, input_device: input_device.unwrap_or_default()}))
            },
            (None, None) => Err("[matrix] section in keyboard.toml is required for non-split keyboard".to_string()),
            _ => Err("Use at most one of [matrix] or [split] in your keyboard.toml!\n-> [matrix] is used to define a normal matrix of non-split keyboard\n-> [split] is used to define a split keyboard\n".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{validate_matrix_dims, validate_ppi, validate_split_config};
    use crate::{
        LayoutTomlConfig, MatrixConfig, MatrixType, PpiConfig, SerialConfig, SplitBoardConfig, SplitConfig,
        SplitConnection,
    };

    fn ppi(ppi: Option<PpiConfig>) -> MatrixConfig {
        MatrixConfig {
            matrix_type: MatrixType::Ppi,
            ppi,
            ..normal(&["r0"], &["c0"])
        }
    }

    #[test]
    fn ppi_matrix_needs_the_nrf52840_col2row_and_a_debounce() {
        assert!(validate_ppi(&ppi(None), "nrf52840", 5, "[matrix]").is_ok());
        assert!(validate_ppi(&ppi(Some(PpiConfig::default())), "nrf52840", 5, "[matrix]").is_ok());
        assert!(validate_ppi(&ppi(None), "nrf52833", 5, "[matrix]").is_err());
        assert!(validate_ppi(&ppi(None), "nrf52840", 0, "[matrix]").is_err());
        let row2col = MatrixConfig {
            row2col: true,
            ..ppi(None)
        };
        assert!(validate_ppi(&row2col, "nrf52840", 5, "[matrix]").is_err());
        let normal_with_ppi = MatrixConfig {
            ppi: Some(PpiConfig::default()),
            ..normal(&["r0"], &["c0"])
        };
        assert!(validate_ppi(&normal_with_ppi, "nrf52840", 5, "[matrix]").is_err());
    }

    #[test]
    fn ppi_matrix_takes_distinct_channels_in_range() {
        let rejected = [
            PpiConfig {
                ppi_channels: (5..=17).collect(),
                ..PpiConfig::default()
            },
            PpiConfig {
                ppi_channels: (0..=11).collect(),
                ..PpiConfig::default()
            },
            PpiConfig {
                ppi_groups: vec![0, 0, 2],
                ..PpiConfig::default()
            },
            PpiConfig {
                gpiote_channels: vec![0, 1, 8],
                ..PpiConfig::default()
            },
        ];
        for config in rejected {
            assert!(
                validate_ppi(&ppi(Some(config.clone())), "nrf52840", 5, "[matrix]").is_err(),
                "{config:?}"
            );
        }
    }

    #[test]
    fn ppi_channels_left_out_take_the_default() {
        let matrix: MatrixConfig =
            toml::from_str("matrix_type = \"ppi\"\n[ppi]\ngpiote_channels = [3, 6, 7]\n").unwrap();
        let ppi = matrix.ppi.unwrap();
        assert_eq!(ppi.gpiote_channels, [3, 6, 7]);
        assert_eq!(ppi.ppi_channels, PpiConfig::default().ppi_channels);
        assert!(toml::from_str::<MatrixConfig>("matrix_type = \"ppi\"\n[ppi]\nchannels = [1]\n").is_err());
    }

    fn normal(rows: &[&str], cols: &[&str]) -> MatrixConfig {
        MatrixConfig {
            matrix_type: MatrixType::Normal,
            row_pins: Some(rows.iter().map(|s| s.to_string()).collect()),
            col_pins: Some(cols.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn pointing_ids_must_be_unique() {
        let mut board = super::UniBodyConfig::default();
        board.input_device.pmw3610 = Some(vec![crate::Pmw3610Config::default()]);
        board.input_device.joystick = Some(vec![crate::JoystickConfig::default()]);
        assert!(
            super::BoardConfig::UniBody(board.clone())
                .validate_pointing_ids()
                .is_err()
        );
        board.input_device.joystick.as_mut().unwrap()[0].id = Some(1);
        assert!(super::BoardConfig::UniBody(board).validate_pointing_ids().is_ok());
    }

    #[test]
    fn normal_matrix_dims_must_match_pins() {
        let m = normal(&["r0", "r1"], &["c0", "c1", "c2"]);
        assert!(validate_matrix_dims(&m, 2, 3, "[matrix]").is_ok());
        assert!(validate_matrix_dims(&m, 3, 3, "[matrix]").is_err()); // too many rows
        assert!(validate_matrix_dims(&m, 2, 2, "[matrix]").is_err()); // too few cols
    }

    #[test]
    fn direct_pin_dims_must_match_grid() {
        let m = MatrixConfig {
            matrix_type: MatrixType::DirectPin,
            direct_pins: Some(vec![vec!["a".into(), "b".into()], vec!["c".into(), "d".into()]]),
            ..Default::default()
        };
        assert!(validate_matrix_dims(&m, 2, 2, "[matrix]").is_ok());
        assert!(validate_matrix_dims(&m, 3, 2, "[matrix]").is_err());
        assert!(validate_matrix_dims(&m, 2, 3, "[matrix]").is_err());
    }

    #[test]
    fn direct_pin_rejects_jagged_rows() {
        let m = MatrixConfig {
            matrix_type: MatrixType::DirectPin,
            direct_pins: Some(vec![vec!["a".into(), "b".into()], vec!["c".into()]]),
            ..Default::default()
        };
        assert!(validate_matrix_dims(&m, 2, 2, "[matrix]").is_err());
    }

    fn board(rows: usize, cols: usize, row_offset: usize, col_offset: usize) -> SplitBoardConfig {
        SplitBoardConfig {
            rows,
            cols,
            row_offset,
            col_offset,
            ..Default::default()
        }
    }

    fn ble_split() -> SplitConfig {
        SplitConfig {
            central: board(2, 2, 0, 0),
            peripheral: vec![board(2, 1, 2, 2)],
            ..Default::default()
        }
    }

    fn layout_4x3() -> LayoutTomlConfig {
        LayoutTomlConfig {
            rows: 4,
            cols: 3,
            map: None,
            default_variant: None,
            shapes: None,
            variant: None,
        }
    }

    #[test]
    fn ble_split_without_addr_is_valid() {
        // Dongle-style setups omit ble_addr entirely
        assert!(validate_split_config(&ble_split(), Some(&layout_4x3())).is_ok());
    }

    #[test]
    fn transport_must_match_connection() {
        let mut split = ble_split();
        split.peripheral[0].serial = Some(vec![SerialConfig::default()]);
        let err = validate_split_config(&split, None).unwrap_err();
        assert!(err.contains("sets `serial`"), "{err}");

        let mut split = ble_split();
        split.connection = SplitConnection::Serial;
        split.central.serial = Some(vec![SerialConfig::default()]);
        split.peripheral[0].serial = Some(vec![SerialConfig::default()]);
        split.peripheral[0].ble_addr = Some([0; 6]);
        let err = validate_split_config(&split, None).unwrap_err();
        assert!(err.contains("sets `ble_addr`"), "{err}");
    }

    #[test]
    fn serial_ports_must_cover_peripherals() {
        let mut split = ble_split();
        split.connection = SplitConnection::Serial;
        split.central.serial = Some(vec![SerialConfig::default()]);
        split.peripheral = vec![board(2, 1, 2, 2), board(2, 1, 2, 0)];
        split.peripheral[0].serial = Some(vec![SerialConfig::default()]);
        split.peripheral[1].serial = Some(vec![SerialConfig::default()]);
        let err = validate_split_config(&split, None).unwrap_err();
        assert!(err.contains("1 serial port(s) for 2 peripheral(s)"), "{err}");

        // Extra central ports beyond the peripheral count are fine
        split.central.serial = Some(vec![SerialConfig::default(); 3]);
        assert!(validate_split_config(&split, None).is_ok());
    }

    #[test]
    fn peripheral_needs_exactly_one_serial_port() {
        let mut split = ble_split();
        split.connection = SplitConnection::Serial;
        split.central.serial = Some(vec![SerialConfig::default()]);
        let err = validate_split_config(&split, None).unwrap_err();
        assert!(err.contains("exactly 1 serial port, got 0"), "{err}");
    }

    #[test]
    fn regions_must_fit_layout() {
        let mut split = ble_split();
        split.peripheral[0].row_offset = 3; // rows 3..5 exceeds 4
        let err = validate_split_config(&split, Some(&layout_4x3())).unwrap_err();
        assert!(err.contains("exceeds [layout]"), "{err}");
    }

    #[test]
    fn overlapping_regions_are_rejected() {
        let mut split = ble_split();
        split.peripheral.push(board(2, 1, 2, 2)); // identical to peripheral #0
        let err = validate_split_config(&split, Some(&layout_4x3())).unwrap_err();
        assert!(err.contains("overlap"), "{err}");
    }

    #[test]
    fn encoder_resolution_must_be_in_range() {
        use crate::EncoderResolution::{Derived, Value};

        assert_eq!(Value(127).resolve(), Ok(127));
        // `pulse * 4` exceeds `u8` here.
        assert_eq!(Derived { detent: 4, pulse: 64 }.resolve(), Ok(64));
        for invalid in [Value(0), Value(128), Derived { detent: 0, pulse: 15 }] {
            assert!(invalid.resolve().is_err());
        }
    }
}
