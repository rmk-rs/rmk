//! A download lives on the connection that unlocked it. Dropping the
//! connection releases the writer without ever marking a partial image.
use rmk_types::protocol::rynk::{DfuRequest, RynkError, RynkMessage};

use crate::dfu::session::Session;
use crate::event::{DfuCmd, DfuTarget};

pub(super) struct Download {
    session: Session,
    target: DfuTarget,
    len: u32,
    crc32: u32,
    written: u32,
}

fn target(alt: u8) -> Result<DfuTarget, RynkError> {
    if alt == 0 {
        return Ok(DfuTarget::Central);
    }
    #[cfg(feature = "dfu_split")]
    if let Some(status) = crate::state::current_peripheral_status(usize::from(alt - 1)) {
        return if status.connected {
            Ok(DfuTarget::ForwardPeripheral(alt - 1))
        } else {
            Err(RynkError::NotReady)
        };
    }
    Err(RynkError::Invalid)
}

pub(super) async fn hash(msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
    let target = target(msg.decode_request()?)?;
    let session = Session::claim().map_err(|_| RynkError::Busy)?;
    let hash = session
        .request(DfuCmd::Hash(target))
        .await
        .map_err(|_| RynkError::NotReady)?;
    msg.encode_response(&hash)
}

pub(super) async fn handle(download: &mut Option<Download>, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
    let offset = match msg.decode_request::<DfuRequest>()? {
        DfuRequest::Start {
            target: alt,
            len,
            crc32,
        } => {
            let target = target(alt)?;
            if len < 8 || len % 4 != 0 || (alt == 0 && len > crate::dfu::image_capacity()) {
                return Err(RynkError::Invalid);
            }
            download.take();
            let session = Session::claim().map_err(|_| RynkError::Busy)?;
            crate::dfu::dfu_lock_check().map_err(|_| RynkError::Locked)?;
            session.start(target);
            *download = Some(Download {
                session,
                target,
                len,
                crc32,
                written: 0,
            });
            0
        }
        DfuRequest::Write { offset, data } => {
            let transfer = download.as_mut().ok_or(RynkError::NotReady)?;
            if offset != transfer.written
                || data.is_empty()
                || data.len() % 4 != 0
                || data.len() as u32 > transfer.len - offset
            {
                return Err(RynkError::Invalid);
            }
            let buf = heapless::Vec::from_slice(&data).map_err(|_| RynkError::Invalid)?;
            let result = transfer
                .session
                .request(DfuCmd::Write(transfer.target, offset, buf))
                .await;
            let Ok(next) = result else {
                download.take();
                return Err(RynkError::StorageFault);
            };
            transfer.written = next;
            crate::sleep::report_activity();
            next
        }
        DfuRequest::Finish => {
            let transfer = download.take().ok_or(RynkError::NotReady)?;
            if transfer.written != transfer.len {
                return Err(RynkError::Invalid);
            }
            transfer
                .session
                .request(DfuCmd::Finish(transfer.target, Some(transfer.crc32)))
                .await
                .map_err(|_| RynkError::StorageFault)?;
            transfer.len
        }
        DfuRequest::Abort => {
            download.take();
            0
        }
    };
    msg.encode_response(&offset)
}
