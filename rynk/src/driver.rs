//! Protocol driver for Rynk: the [`Client`] with its request and topic
//! methods, and the [`Driver`] that moves the bytes. Sessions are created by
//! [`RynkDevice::connect`](crate::RynkDevice::connect).
//!
//! ## Frame flow
//!
//! A frame is a 3-byte header (`CMD u16 LE | SEQ u8`) plus a postcard
//! payload. On the wire it is COBS-encoded and ends with a `0x00`, so after
//! any garbage the stream finds the next frame boundary again on its own.
//! [`encode_frame`] builds outgoing frames, a [`Deframer`] cuts incoming
//! ones back out of the byte stream, and the driver routes each frame by the
//! topic bit in its CMD:
//!
//! ```text
//! request()    encode → message ─→ Driver: write_all
//! Driver: read → deframe → route by the CMD topic bit:
//!          topic frame → decode → topics ─→ next_topic()
//!          reply frame → SEQ-matched slot ─→ request(): decode
//! ```
//!
//! ## Session lifecycle
//!
//! [`Driver::run`] returns when the link dies. There is no in-band death
//! signal: a call waiting on a dead session never finishes on its own. So run
//! the driver in the same `select` as everything that awaits on the
//! [`Client`] — see the crate docs for how to set this up.

#[cfg(feature = "alloc")]
use alloc::{string::String, vec, vec::Vec};
#[cfg(feature = "alloc")]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::{AtomicU8, Ordering};

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, TrySendError};
use embassy_sync::signal::Signal;
use embedded_io_async::{Error as _, ErrorKind, Read, Write};
use rmk_types::protocol::rynk::command::Endpoint;
use rmk_types::protocol::rynk::{
    Cmd, Deframer, DeviceCapabilities, RYNK_HEADER_SIZE, RynkError, RynkHeader, TopicEvent, encode_frame, max_wire_size,
};
use thiserror::Error;

type CS = CriticalSectionRawMutex;

// Each JS promise needs its own waker while waiting for a slot.
#[cfg(all(feature = "wasm", target_arch = "wasm32"))]
type FreeSlots = futures_intrusive::channel::LocalChannel<usize, [usize; MAX_IN_FLIGHT]>;
#[cfg(not(all(feature = "wasm", target_arch = "wasm32")))]
type FreeSlots = Channel<CS, usize, MAX_IN_FLIGHT>;

/// One whole frame as owned bytes: either a COBS-encoded request waiting for
/// the writer, or a decoded reply handed back to the requester. The no-alloc
/// capacity is the firmware's frame-buffer size, so any frame the firmware
/// can send or accept fits.
#[cfg(feature = "alloc")]
type FrameBytes = Vec<u8>;
#[cfg(not(feature = "alloc"))]
type FrameBytes = heapless::Vec<u8, { rmk_types::constants::RYNK_BUFFER_SIZE }>;

/// How many topic events can queue up before the oldest is dropped.
const TOPIC_QUEUE_CAPACITY: usize = 8;

/// Errors from Rynk host.
#[derive(Debug, Error)]
pub enum RynkHostError {
    #[error("transport disconnected")]
    Disconnected,
    #[error("io error: {0:?}")]
    Io(ErrorKind),
    /// A transport step (GATT attach, port open, …) failed. The detail string
    /// is what a device picker or GUI shows when the chosen device can't be
    /// reached.
    #[cfg(feature = "alloc")]
    #[error("transport {0} failed: {1}")]
    Transport(&'static str, String),
    #[cfg(feature = "alloc")]
    #[error("device not found: {0}")]
    DeviceNotFound(String),

    #[error(
        "protocol version mismatch: firmware speaks v{firmware_major}.{firmware_minor}, this tool speaks \
         v{host_major}.{host_minor}. Update the firmware or the tool so both speak the same version."
    )]
    VersionMismatch {
        firmware_major: u8,
        firmware_minor: u8,
        host_major: u8,
        host_minor: u8,
    },

    /// The firmware received the request but answered with an error.
    #[error("device rejected {0:?}")]
    Rejected(RynkError),
    /// The request failed to encode or exceeds the device's advertised
    /// `max_payload_size`.
    #[error("request {0:?} does not fit the device buffer (or failed to encode)")]
    Encode(Cmd),
    #[error("response decode failed for {cmd:?}: {source}")]
    Deserialize { cmd: Cmd, source: postcard::Error },
    /// Decompressing or decoding the `GetLayout` blob failed.
    #[cfg(feature = "alloc")]
    #[error("layout blob decode failed: {0}")]
    Layout(String),
    #[error("response for {cmd:?} had trailing bytes")]
    TrailingBytes { cmd: Cmd },
    #[error("response cmd mismatch: sent {sent:?}, got {got:?}")]
    CmdMismatch { sent: Cmd, got: Cmd },
    /// The device's capabilities lack this command, so nothing was sent.
    #[error("device does not support {0:?}: {1}")]
    Unsupported(Cmd, &'static str),
}

/// Convert a host error into a JS `Error` whose `name` is a stable kind
/// string, so JS code can match on it.
#[cfg(feature = "wasm")]
impl From<RynkHostError> for wasm_bindgen::JsValue {
    fn from(e: RynkHostError) -> Self {
        let kind = match &e {
            RynkHostError::Disconnected => "Disconnected",
            RynkHostError::Io(_) | RynkHostError::Transport(..) => "TransportError",
            RynkHostError::DeviceNotFound(_) => "DeviceNotFound",
            RynkHostError::Rejected(_) => "Rejected",
            RynkHostError::Unsupported(..) => "Unsupported",
            RynkHostError::VersionMismatch { .. } => "VersionMismatch",
            RynkHostError::Encode(_) => "RequestEncodeError",
            RynkHostError::Deserialize { .. } => "ResponseDecodeError",
            RynkHostError::Layout(_) => "LayoutDecodeError",
            RynkHostError::TrailingBytes { .. } => "ResponseTrailingBytes",
            RynkHostError::CmdMismatch { .. } => "ResponseCommandMismatch",
        };
        let err = js_sys::Error::new(&e.to_string());
        err.set_name(kind);
        err.into()
    }
}

/// How many requests can be in flight at once. Callers beyond this wait on
/// the free-list until a slot opens. No-alloc builds hold a full frame buffer
/// per slot, so they stay at one slot instead of paying RAM for four.
pub const MAX_IN_FLIGHT: usize = if cfg!(feature = "alloc") { 4 } else { 1 };

#[cfg(feature = "alloc")]
struct Outgoing {
    cmd: Cmd,
    // An index alone can refer to a new request after cancellation.
    waiter: Option<(u8, u8)>,
    frame: FrameBytes,
}
#[cfg(not(feature = "alloc"))]
type Outgoing = FrameBytes;

/// One in-flight request: the SEQ it waits for (0 means the slot is free;
/// real SEQs cycle `1..=255`) and the signal its reply arrives on.
struct Slot {
    seq: AtomicU8,
    #[cfg(feature = "alloc")]
    needs_full_reply: AtomicBool,
    resp: Signal<CS, FrameBytes>,
}

/// Frees the slot on drop, so a cancelled request's late reply is dropped as
/// unmatched instead of reaching the slot's next user.
struct SlotGuard<'a> {
    client: &'a Client,
    idx: usize,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        let slot = &self.client.slots[self.idx];
        slot.seq.store(0, Ordering::Release);
        #[cfg(feature = "alloc")]
        slot.needs_full_reply.store(false, Ordering::Release);
        slot.resp.reset();
        // Capacity equals the slot count, so the free-list always has room.
        let _ = self.client.free.try_send(self.idx);
    }
}

/// The Rynk protocol surface: typed requests plus the topic stream. Both
/// take `&self`, so one shared client can serve request calls and a topic
/// loop at the same time. Up to `MAX_IN_FLIGHT` requests can run
/// concurrently; replies are matched back by SEQ, so they may complete in
/// any order. Moving the actual bytes is [`Driver::run`]'s job.
pub struct Client {
    /// A slot per request avoids competing for the channel's single sender waker.
    message: Channel<CS, Outgoing, MAX_IN_FLIGHT>,
    /// In-flight requests; the driver delivers each reply here by SEQ.
    slots: [Slot; MAX_IN_FLIGHT],
    /// Free slot indices. Receiving an index claims that slot, so callers
    /// beyond [`MAX_IN_FLIGHT`] wait here instead of flooding the device.
    free: FreeSlots,
    /// Driver → topic consumer, decoded as they arrive. When full the oldest
    /// is dropped: topics are best-effort by contract, and a missed push can
    /// be recovered with the matching `get_*` call.
    topics: Channel<CS, TopicEvent, TOPIC_QUEUE_CAPACITY>,
    /// Request SEQ, cycling through `1..=255`.
    next_seq: AtomicU8,
    /// Capability snapshot from the connect handshake;
    /// [`RynkDevice::connect`](crate::RynkDevice::connect) fills it in before
    /// the client is shared.
    pub(crate) capabilities: DeviceCapabilities,
}

impl Client {
    pub(crate) fn new() -> Self {
        let free = FreeSlots::new();
        for idx in 0..MAX_IN_FLIGHT {
            let _ = free.try_send(idx);
        }
        Self {
            message: Channel::new(),
            slots: core::array::from_fn(|_| Slot {
                seq: AtomicU8::new(0),
                #[cfg(feature = "alloc")]
                needs_full_reply: AtomicBool::new(false),
                resp: Signal::new(),
            }),
            free,
            topics: Channel::new(),
            next_seq: AtomicU8::new(1),
            capabilities: DeviceCapabilities::default(),
        }
    }

    /// Receive the next topic push. Topics the driver did not recognize were
    /// already skipped when they arrived.
    ///
    /// If the link dies this never finishes on its own; the surrounding
    /// `select` must cancel it (see the module docs).
    pub async fn next_topic(&self) -> TopicEvent {
        self.topics.receive().await
    }

    /// One typed request/response round trip for endpoint `E`.
    ///
    /// No built-in timeout (this crate has no async runtime): a silent peer
    /// or a dead link keeps this pending until the surrounding `select`
    /// cancels it; callers that need a deadline use their runtime's timeout.
    /// Dropping the call frees its slot. The writer skips cancelled requests
    /// in the pipeline, but a write already in progress can still take effect.
    pub(crate) async fn request<E: Endpoint>(&self, req: &E::Request) -> Result<E::Response, RynkHostError> {
        self.request_inner::<E>(req, false).await
    }

    pub(crate) async fn request_inner<E: Endpoint>(
        &self,
        req: &E::Request,
        _allow_short_page: bool,
    ) -> Result<E::Response, RynkHostError> {
        let cmd = E::CMD;
        let idx = self.free.receive().await;
        #[cfg(all(feature = "wasm", target_arch = "wasm32"))]
        let idx = idx.expect("the free list never closes");
        let _guard = SlotGuard { client: self, idx };
        let slot = &self.slots[idx];
        #[cfg(feature = "alloc")]
        if !_allow_short_page
            && matches!(
                cmd,
                Cmd::GetLayout | Cmd::GetKeymapBulk | Cmd::GetComboBulk | Cmd::GetMorseBulk
            )
        {
            slot.needs_full_reply.store(true, Ordering::Release);
        }
        self.send::<E>(Some(idx), req).await?;
        let bytes = slot.resp.wait().await;
        // The Deframer never yields a frame shorter than the header, so this
        // slice cannot panic.
        let header = RynkHeader::parse(bytes[..RYNK_HEADER_SIZE].try_into().unwrap());
        if header.cmd != cmd {
            return Err(RynkHostError::CmdMismatch {
                sent: cmd,
                got: header.cmd,
            });
        }
        // Trailing bytes mean the firmware sent a different type than we
        // expect; reject instead of silently accepting a prefix.
        match postcard::take_from_bytes::<Result<E::Response, RynkError>>(&bytes[RYNK_HEADER_SIZE..]) {
            Err(source) => Err(RynkHostError::Deserialize { cmd, source }),
            Ok((_, rest)) if !rest.is_empty() => Err(RynkHostError::TrailingBytes { cmd }),
            Ok((env, _)) => env.map_err(RynkHostError::Rejected),
        }
    }

    /// Only commands expecting a reply have a slot.
    pub(crate) async fn send<E: Endpoint>(&self, idx: Option<usize>, req: &E::Request) -> Result<(), RynkHostError> {
        let cmd = E::CMD;
        let limit = max_wire_size(RYNK_HEADER_SIZE + self.capabilities.max_payload_size as usize);
        #[cfg(feature = "alloc")]
        let mut frame = vec![0; limit];
        #[cfg(not(feature = "alloc"))]
        let mut frame = {
            let mut buf = FrameBytes::new();
            buf.resize(limit.min(buf.capacity()), 0).unwrap();
            buf
        };

        // SEQ 0 marks a free slot.
        let seq = self
            .next_seq
            .update(Ordering::Relaxed, Ordering::Relaxed, |s| s.wrapping_add(1).max(1));
        let len = encode_frame(&mut frame, RynkHeader { cmd, seq }, req).map_err(|_| RynkHostError::Encode(cmd))?;
        frame.truncate(len);
        if let Some(i) = idx {
            self.slots[i].resp.reset();
            self.slots[i].seq.store(seq, Ordering::Release);
        }
        #[cfg(feature = "alloc")]
        let frame = Outgoing {
            cmd,
            waiter: idx.map(|i| (i as u8, seq)),
            frame,
        };
        self.message.send(frame).await;
        Ok(())
    }

    #[cfg(feature = "alloc")]
    async fn next_write(&self, pending: &mut Option<Outgoing>) -> FrameBytes {
        use rmk_types::protocol::rynk::RYNK_HID_REPORT_SIZE;

        let cancelled = |req: &Outgoing| {
            req.waiter
                .is_some_and(|(i, seq)| self.slots[i as usize].seq.load(Ordering::Acquire) != seq)
        };
        let mut first = match pending.take() {
            Some(req) => req,
            None => self.message.receive().await,
        };
        while cancelled(&first) {
            first = self.message.receive().await;
        }
        let can_share = |cmd: Cmd| {
            matches!(
                cmd,
                Cmd::GetFork
                    | Cmd::GetEncoderAction
                    | Cmd::GetKeymapBulk
                    | Cmd::GetComboBulk
                    | Cmd::GetMorseBulk
                    | Cmd::GetDeviceInfo
                    | Cmd::GetBehaviorConfig
                    | Cmd::GetDefaultLayer
                    | Cmd::GetLockStatus
                    | Cmd::GetBatteryStatus
                    | Cmd::GetCurrentLayer
                    | Cmd::GetLedIndicator
                    | Cmd::GetMatrixState
                    | Cmd::GetSleepState
                    | Cmd::GetWpm
                    | Cmd::GetConnectionStatus
                    | Cmd::GetPeripheralStatus
            )
        };
        let caps = &self.capabilities;
        let limit = match first.cmd {
            // Trailing requests share the firmware buffer with the macro reply.
            Cmd::GetMacro => {
                RYNK_HID_REPORT_SIZE.min(caps.max_payload_size.saturating_sub(caps.macro_space_size) as usize)
            }
            cmd if can_share(cmd) => {
                RYNK_HID_REPORT_SIZE.min(max_wire_size(RYNK_HEADER_SIZE + caps.max_payload_size as usize))
            }
            _ => return first.frame,
        };
        while first.frame.len() < limit
            && let Ok(next) = self.message.try_receive()
        {
            if cancelled(&next) {
                continue;
            }
            let compatible = if first.cmd == Cmd::GetMacro {
                next.cmd == Cmd::GetMacro
            } else {
                can_share(next.cmd)
            };
            // GATT can deliver successive writes together. A trailing batch can squeeze an earlier reply.
            if !compatible
                || first.frame.len() + next.frame.len() > limit
                || self.slots.iter().any(|s| s.needs_full_reply.load(Ordering::Acquire))
            {
                *pending = Some(next);
                break;
            }
            first.frame.extend_from_slice(&next.frame);
        }
        first.frame
    }
}

/// Receive buffer size on alloc builds — the largest frame that can be
/// received. If a frame overflows it, or a flood of bytes never contains a
/// `0x00` delimiter, the [`Deframer`] throws the data away and resyncs at
/// the next delimiter.
#[cfg(feature = "alloc")]
const RX_BUFFER_SIZE: usize = 128 * 1024;

/// Moves the bytes for one session. Owns the transport's read and write
/// halves plus the receive state: incoming bytes land in the tail of `buf`,
/// and the [`Deframer`] cuts whole COBS frames back out of it in place.
/// No-alloc builds size `buf` to the firmware's frame buffer.
pub struct Driver<R: Read, W: Write> {
    reader: R,
    writer: W,
    // Keep the first unbatched request across cancellation of the WASM pump.
    #[cfg(feature = "alloc")]
    pending: Option<Outgoing>,
    #[cfg(feature = "alloc")]
    buf: Vec<u8>,
    #[cfg(not(feature = "alloc"))]
    buf: [u8; rmk_types::constants::RYNK_BUFFER_SIZE],
    df: Deframer,
}

impl<R: Read, W: Write> Driver<R, W> {
    pub(crate) fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            #[cfg(feature = "alloc")]
            pending: None,
            #[cfg(feature = "alloc")]
            buf: vec![0; RX_BUFFER_SIZE],
            #[cfg(not(feature = "alloc"))]
            buf: [0; rmk_types::constants::RYNK_BUFFER_SIZE],
            df: Deframer::new(),
        }
    }

    /// Move bytes in both directions until the link dies, then return the
    /// error that ended it.
    ///
    /// Takes `&mut self` so it can be called again after being cancelled: the
    /// receive state lives in the struct, so a cancelled run (a `select`
    /// exit, wasm's call-at-a-time pumping) loses no bytes.
    pub async fn run(&mut self, client: &Client) -> RynkHostError {
        let (buf, df) = (&mut self.buf, &mut self.df);
        let rx_loop = async {
            loop {
                // No await between `read` and `commit`, so cancelling `run`
                // cannot lose bytes that were already read.
                let n = match self.reader.read(df.tail(buf)).await {
                    Ok(0) => break RynkHostError::Disconnected,
                    Ok(n) => n,
                    Err(e) => break RynkHostError::Io(e.kind()),
                };
                df.commit(n);
                // Cut out every complete frame this read finished. The
                // Deframer decodes in place and skips past any garbage on its
                // own.
                while let Some(len) = df.next(buf) {
                    let frame = &buf[..len];
                    let header = RynkHeader::parse(frame[..RYNK_HEADER_SIZE].try_into().unwrap());
                    if header.cmd.is_topic() {
                        let Some(event) = TopicEvent::decode(header.cmd, &frame[RYNK_HEADER_SIZE..]) else {
                            log::debug!("rynk: unknown topic {:?}, skipped", header.cmd);
                            continue;
                        };
                        if let Err(TrySendError::Full(event)) = client.topics.try_send(event) {
                            // The read loop must never block; drop the oldest
                            // topic instead.
                            let _ = client.topics.try_receive();
                            log::debug!("rynk: topic queue full, dropped oldest");
                            let _ = client.topics.try_send(event);
                        }
                    } else if header.seq != 0 {
                        // Late replies to cancelled requests and fire-and-forget echoes have no waiter.
                        if let Some(slot) = client
                            .slots
                            .iter()
                            .find(|s| s.seq.load(Ordering::Acquire) == header.seq)
                        {
                            slot.resp.signal(FrameBytes::from_iter(frame.iter().copied()));
                        } else {
                            log::debug!("rynk: unmatched reply {:?} seq {}, dropped", header.cmd, header.seq);
                        }
                    }
                }
            }
        };

        let tx_loop = async {
            // Send a lone `0x00` first so stale bytes in the peer's receive
            // buffer (an OS port probe, a prior session's half-frame) end as
            // garbage instead of merging with our first request.
            if let Err(e) = self.writer.write_all(&[0]).await {
                return RynkHostError::Io(e.kind());
            }
            loop {
                #[cfg(feature = "alloc")]
                let frame = client.next_write(&mut self.pending).await;
                #[cfg(not(feature = "alloc"))]
                let frame = client.message.receive().await;
                if let Err(e) = self.writer.write_all(&frame).await {
                    break RynkHostError::Io(e.kind());
                }
            }
        };

        match select(tx_loop, rx_loop).await {
            Either::First(e) | Either::Second(e) => e,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
