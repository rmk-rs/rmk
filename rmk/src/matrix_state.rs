use rmk_types::key_position::KeyPos;

use crate::MAX_MATRIX_KEYS;
use crate::event::{KeyboardEvent, KeyboardEventSource};

/// Pressed state of a key matrix, one bit per key in row-major order.
pub struct MatrixState {
    state: [u8; MAX_MATRIX_KEYS.div_ceil(8)],
    row: usize,
    col: usize,
}

impl MatrixState {
    pub fn new(row: usize, col: usize) -> Self {
        Self {
            state: [0; MAX_MATRIX_KEYS.div_ceil(8)],
            row,
            col,
        }
    }

    pub fn update(&mut self, event: &KeyboardEvent) {
        if let KeyboardEventSource::Key(KeyPos { row, col }) = event.source {
            let Some(index) = self.index(row, col) else {
                warn!("Matrix update out of bounds");
                return;
            };
            self.set(index, event.pressed);
        }
    }

    /// `index` comes from [`Self::index`].
    pub(crate) fn set(&mut self, index: usize, pressed: bool) {
        let mask = 1 << (index % 8);
        if pressed {
            self.state[index / 8] |= mask;
        } else {
            self.state[index / 8] &= !mask;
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
        let Some(index) = self.index(row, col) else {
            warn!("Matrix read out of bounds");
            return false;
        };
        self.state[index / 8] & (1 << (index % 8)) != 0
    }

    /// `None` for a position outside the matrix or past `max_matrix_keys`.
    pub(crate) fn index(&self, row: u8, col: u8) -> Option<usize> {
        let index = row as usize * self.col + col as usize;
        if row as usize >= self.row || col as usize >= self.col || index >= MAX_MATRIX_KEYS {
            return None;
        }
        Some(index)
    }
}
