pub mod central;
pub mod peripheral;

use postcard::experimental::max_size::MaxSize;
use trouble_host::types::gatt_traits::AsGatt;

use super::SplitMessage;
use super::driver::SplitDriverError;
pub use crate::storage::schema::PeerAddress;

// A slot swap can take 45+ seconds. Keep looking for the saved partner
// through the swap before allowing another keyboard to claim this half.
fn reconnect_timeout(seconds: u64) -> embassy_time::Duration {
    embassy_time::Duration::from_secs(if cfg!(feature = "dfu_split") { 90 } else { seconds })
}

#[derive(Clone)]
pub(crate) struct GattSplitMessage {
    buf: [u8; SplitMessage::POSTCARD_MAX_SIZE],
    len: usize,
}

impl Default for GattSplitMessage {
    fn default() -> Self {
        Self {
            buf: [0; SplitMessage::POSTCARD_MAX_SIZE],
            len: 0,
        }
    }
}

impl TryFrom<&SplitMessage> for GattSplitMessage {
    type Error = SplitDriverError;

    fn try_from(value: &SplitMessage) -> Result<Self, Self::Error> {
        let mut buf = [0; SplitMessage::POSTCARD_MAX_SIZE];
        let encoded = postcard::to_slice(value, &mut buf).map_err(|e| {
            error!("Postcard serialize split message error: {}", e);
            SplitDriverError::SerializeError
        })?;

        let len = encoded.len();

        Ok(Self { buf, len })
    }
}

impl AsGatt for GattSplitMessage {
    const MIN_SIZE: usize = 0;

    const MAX_SIZE: usize = SplitMessage::POSTCARD_MAX_SIZE;

    fn as_gatt(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}
