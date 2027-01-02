//! Macro handlers: one whole macro per request.

use rmk_types::keyboard_macros::MacroOp;
use rmk_types::protocol::rynk::command::{GetMacro, SetMacro};
use rmk_types::protocol::rynk::{RynkError, RynkMessage};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};

use super::super::RynkService;
use super::HandleBulk;
use super::bulk::take_element;
use crate::{MACRO_SPACE_SIZE, MAX_MACROS};

/// Borrowed wire-equivalent of [`rmk_types::keyboard_macros::Macro`] so
/// `GetMacro` encodes straight from the macro buffer without materializing a
/// `heapless::Vec<u8, MACRO_SPACE_SIZE>` on the stack.
struct MacroRef<'a> {
    bytes: &'a [u8],
    count: usize,
}

impl Serialize for MacroRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.count))?;
        let mut rest = self.bytes;
        while let Ok((op, tail)) = postcard::take_from_bytes::<MacroOp>(rest) {
            seq.serialize_element(&op)?;
            rest = tail;
        }
        seq.end()
    }
}

impl HandleBulk<GetMacro> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let idx = msg.decode_request::<u8>()?;
        if idx as usize >= MAX_MACROS {
            return Err(RynkError::Invalid);
        }
        self.ctx.keymap.macros(|m| {
            let bytes = m.slot(idx);
            let mut rest = bytes;
            let mut count = 0;
            while !rest.is_empty() {
                rest = postcard::take_from_bytes::<MacroOp>(rest)
                    .map_err(|_| RynkError::StorageFault)?
                    .1;
                count += 1;
            }
            msg.encode_response(&MacroRef { bytes, count })
        })
    }
}

impl HandleBulk<SetMacro> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let mut cursor = msg.payload();
        let index = take_element::<u8>(&mut cursor)?;
        let count = take_element::<usize>(&mut cursor)?;
        let ops_start = cursor;
        for _ in 0..count {
            take_element::<MacroOp>(&mut cursor)?;
        }
        let ops_bytes = &ops_start[..ops_start.len() - cursor.len()];
        // A macro past the buffer never decodes into `Macro`: answer `Malformed` before `Invalid`.
        if ops_bytes.len() > MACRO_SPACE_SIZE {
            return Err(RynkError::Malformed);
        }
        if index as usize >= MAX_MACROS {
            return Err(RynkError::Invalid);
        }
        #[cfg(feature = "storage")]
        {
            let changed = self
                .ctx
                .keymap
                .macros(|m| m.set_slot(index, ops_bytes))
                .ok_or(RynkError::Invalid)?;
            crate::keymap::macros::persist(self.ctx.keymap, changed)
                .await
                .map_err(|()| RynkError::StorageFault)?;
            msg.encode_response(&())
        }
        #[cfg(not(feature = "storage"))]
        {
            Err(RynkError::Unimplemented)
        }
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::action::Action;
    use rmk_types::keyboard_macros::Macro;
    use rmk_types::keycode::{HidKeyCode, KeyCode};

    use super::*;

    #[test]
    fn macro_ref_matches_macro_wire_bytes() {
        let samples: &[&[MacroOp]] = &[
            &[],
            &[
                MacroOp::Press(Action::Key(KeyCode::Hid(HidKeyCode::LShift))),
                MacroOp::Char(b'a'),
                MacroOp::Delay(300),
                MacroOp::PauseForRelease,
                MacroOp::Release(Action::Key(KeyCode::Hid(HidKeyCode::LShift))),
            ],
        ];
        for ops in samples {
            let owned = Macro::from_slice(ops).unwrap();
            let borrowed = MacroRef {
                bytes: owned.as_bytes(),
                count: ops.len(),
            };
            let mut a = [0u8; 64];
            let mut b = [0u8; 64];
            let enc_a = postcard::to_slice(&owned, &mut a).unwrap();
            let enc_b = postcard::to_slice(&borrowed, &mut b).unwrap();
            assert_eq!(enc_a, enc_b);
        }
    }
}
