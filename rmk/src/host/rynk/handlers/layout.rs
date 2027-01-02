//! Layout handler — serves the opaque blob over the built-in `GetLayout`.

use rmk_types::protocol::rynk::command::GetLayout;
use rmk_types::protocol::rynk::{RYNK_BLE_CHUNK_SIZE, RynkError, RynkMessage};
use serde::Serialize;

use super::super::RynkService;
use super::HandleBulk;

/// Borrowed wire-equivalent of [`rmk_types::protocol::rynk::LayoutChunk`] so
/// `GetLayout` encodes straight from the static blob without materializing a
/// `Vec<u8, 244>` on the stack.
#[derive(Serialize)]
struct LayoutChunkRef<'a> {
    total_len: u32,
    bytes: &'a [u8],
}

impl HandleBulk<GetLayout> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let offset = msg.decode_request::<u32>()?;
        let blob = self.ctx.layout_blob();
        let total_len = blob.len() as u32;
        let start = (offset as usize).min(blob.len());
        let end = (start + RYNK_BLE_CHUNK_SIZE).min(blob.len());
        msg.encode_response(&LayoutChunkRef {
            total_len,
            bytes: &blob[start..end],
        })
    }
}

#[cfg(test)]
mod tests {
    use heapless::Vec;
    use rmk_types::protocol::rynk::LayoutChunk;

    use super::*;

    #[test]
    fn layout_chunk_ref_matches_layout_chunk_wire_bytes() {
        for sample in [&[][..], &[0x0a, 0x0b, 0x0c][..], &[0x5a; RYNK_BLE_CHUNK_SIZE][..]] {
            let owned = LayoutChunk {
                total_len: 300,
                bytes: Vec::from_slice(sample).unwrap(),
            };
            let borrowed = LayoutChunkRef {
                total_len: 300,
                bytes: sample,
            };
            let mut a = [0u8; 300];
            let mut b = [0u8; 300];
            let enc_a = postcard::to_slice(&owned, &mut a).unwrap();
            let enc_b = postcard::to_slice(&borrowed, &mut b).unwrap();
            assert_eq!(enc_a, enc_b);
        }
    }
}
