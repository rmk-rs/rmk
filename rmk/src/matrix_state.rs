use rmk_types::key_position::KeyPos;

use crate::event::{KeyboardEvent, KeyboardEventSource};

/// Most positions a [`MatrixState`] can track.
pub(crate) const MATRIX_STATE_MAX_KEYS: usize = 256;

/// Pressed state of a key matrix, one bit per position.
pub struct MatrixState {
    // One bit per key, row-major.
    state: [u8; MATRIX_STATE_MAX_KEYS / 8],
    row: usize,
    col: usize,
}

impl MatrixState {
    pub fn new(row: usize, col: usize) -> Self {
        assert!(row * col <= MATRIX_STATE_MAX_KEYS, "Matrix too large for MatrixState");
        Self {
            state: [0; MATRIX_STATE_MAX_KEYS / 8],
            row,
            col,
        }
    }

    pub fn update(&mut self, event: &KeyboardEvent) {
        if let KeyboardEventSource::Key(KeyPos { row, col }) = event.source {
            if row as usize >= self.row || col as usize >= self.col {
                warn!("Matrix read out of bounds");
                return;
            }
            let index = row as usize * self.col + col as usize;
            let mask = 1 << (index % 8);
            if event.pressed {
                self.state[index / 8] |= mask;
            } else {
                self.state[index / 8] &= !mask;
            }
        }
    }

    /// Copy the bitmap out in natural row-major order, each row padded to whole
    /// bytes (bit 0 = col 0, low byte first within a row) — the Rynk
    /// `MatrixState` wire order. Bytes past the end of `target` are dropped.
    pub fn read_all(&self, target: &mut [u8]) {
        let row_len = self.col.div_ceil(8);
        let n = (self.row * row_len).min(target.len());
        target[..n].fill(0);
        for row in 0..self.row {
            for col in 0..self.col {
                let byte = row * row_len + col / 8;
                if byte < n && self.read(row as u8, col as u8) {
                    target[byte] |= 1 << (col % 8);
                }
            }
        }
    }

    pub fn read(&self, row: u8, col: u8) -> bool {
        if row as usize >= self.row || col as usize >= self.col {
            warn!("Matrix read out of bounds");
            return false;
        }
        let index = row as usize * self.col + col as usize;
        self.state[index / 8] & (1 << (index % 8)) != 0
    }
}
