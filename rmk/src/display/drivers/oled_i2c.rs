//! I2C interface for OLED displays.

use display_interface::{AsyncWriteOnlyDataCommand, DataFormat, DisplayError};
use embedded_hal_async::i2c::I2c;

/// A row of the widest supported display, the 160-column SH1108.
const MAX_PAYLOAD: usize = 160;

/// I2C interface that sends a whole row of the frame in one transfer.
///
/// `display_interface_i2c::I2CInterface` splits data into 16-byte transfers, each of which costs
/// an address byte, a control byte and a task wake-up.
pub struct OledI2c<I2C> {
    i2c: I2C,
    address: u8,
    /// Control byte and payload of one transfer.
    transfer: [u8; 1 + MAX_PAYLOAD],
}

impl<I2C: I2c> OledI2c<I2C> {
    pub fn new(i2c: I2C, address: u8) -> Self {
        Self {
            i2c,
            address,
            transfer: [0; 1 + MAX_PAYLOAD],
        }
    }

    async fn write(&mut self, control: u8, payload: DataFormat<'_>) -> Result<(), DisplayError> {
        let DataFormat::U8(payload) = payload else {
            return Err(DisplayError::DataFormatNotImplemented);
        };
        self.transfer[0] = control;
        for chunk in payload.chunks(MAX_PAYLOAD) {
            self.transfer[1..=chunk.len()].copy_from_slice(chunk);
            self.i2c
                .write(self.address, &self.transfer[..=chunk.len()])
                .await
                .map_err(|_| DisplayError::BusWriteError)?;
        }
        Ok(())
    }
}

impl<I2C: I2c> AsyncWriteOnlyDataCommand for OledI2c<I2C> {
    async fn send_commands(&mut self, commands: DataFormat<'_>) -> Result<(), DisplayError> {
        self.write(0x00, commands).await
    }

    async fn send_data(&mut self, data: DataFormat<'_>) -> Result<(), DisplayError> {
        self.write(0x40, data).await
    }
}

#[cfg(test)]
mod tests {
    use std::vec;

    use embedded_hal_mock::eh1::i2c::{Mock, Transaction};

    use super::*;
    use crate::test_support::test_block_on as block_on;

    #[test]
    fn a_row_is_sent_in_one_transfer() {
        let mut row = vec![0x40];
        row.extend([0xA5; 128]);
        let mut i2c = Mock::new(&[
            Transaction::write(0x3C, vec![0x00, 0xB0]),
            Transaction::write(0x3C, row),
        ]);
        let mut interface = OledI2c::new(i2c.clone(), 0x3C);
        block_on(async {
            interface.send_commands(DataFormat::U8(&[0xB0])).await.unwrap();
            interface.send_data(DataFormat::U8(&[0xA5; 128])).await.unwrap();
        });
        i2c.done();
    }

    #[test]
    fn data_longer_than_a_row_is_split() {
        let mut first = vec![0x40];
        first.extend([1; MAX_PAYLOAD]);
        let mut i2c = Mock::new(&[
            Transaction::write(0x3C, first),
            Transaction::write(0x3C, vec![0x40, 1, 1]),
        ]);
        let mut interface = OledI2c::new(i2c.clone(), 0x3C);
        block_on(interface.send_data(DataFormat::U8(&[1; MAX_PAYLOAD + 2]))).unwrap();
        i2c.done();
    }
}
