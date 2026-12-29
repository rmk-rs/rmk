//! The central registers optional embedded images here. Both embedded updates
//! and host downloads use the same transfer in `split::dfu`.
//!
//! The first chunk waits for local authorization. The central checks up to four
//! outstanding replies in order, then compares its CRC with the peripheral's
//! flash readback. Only a match allows the peripheral to activate the image.
//! Embedded transfers may restart from zero up to three times in total. A host
//! must authorize a new download after failure.
mod central;

pub use central::{get_firmware_update_data, set_firmware_update_data};
