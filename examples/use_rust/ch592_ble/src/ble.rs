//! CH592 low-stack `embassy-crypto` drivers for Trouble Host SMP.
//!
//! - Uses `p256-min`'s built-in `embassy-crypto` P-256 ECDH driver.
//! - Supplies the host `embassy-crypto` RNG driver backed by `wchble`'s
//!   `ChaCha20Drbg` (RMK #1711 decouples built-in RNG from `_ble`).
//! - Registers CH592 hardware RF-AES (`Ch592Aes`) with a 48-byte-stack
//!   on-the-fly FIPS 197 fallback and compact 50-byte `CmacState` for SMP
//!   (implementing `embassy#7924` `encrypt_block`/`decrypt_block` and
//!   `embassy#7923` `finalize_reset`).
//! - Uses `wchble`'s native zero-buffer `SoftController` directly (`wchble#137`).

extern crate p256_min as _;

use core::cell::UnsafeCell;

use embassy_crypto::driver::{Aes128Cmac, Aes128Ecb, InOutBuf, Rng};
use wchble::crypto::AesEngine;
use wchble::rand::ChaCha20Drbg;
use wchble::rf::family::ch592::Ch592Aes;

// --- Host embassy-crypto RNG driver (independent ChaCha20 stream) ---

struct RngCell(UnsafeCell<Option<ChaCha20Drbg>>);

// SAFETY: single-core cooperative firmware; seeded once at boot before the BLE
// stack runs, and polled solely from the host task (never from an ISR).
unsafe impl Sync for RngCell {}

static HOST_RNG: RngCell = RngCell(UnsafeCell::new(None));

/// Seed the host `embassy-crypto` RNG stream before starting RMK BLE.
pub fn seed_host_rng(seed: &[u8; 32]) {
    // SAFETY: called once at boot before any concurrent reader exists.
    unsafe {
        *HOST_RNG.0.get() = Some(ChaCha20Drbg::from_seed(seed));
    }
}

struct RngDriver;

impl Rng for RngDriver {
    fn fill_bytes(buf: &mut [u8]) {
        // SAFETY: single-threaded host context after `seed_host_rng`.
        unsafe {
            (*HOST_RNG.0.get())
                .as_mut()
                .expect("host RNG used before seeding")
                .fill(buf);
        }
    }
}

embassy_crypto::rng_impl!(RngDriver);

// --- Low-stack CH592 hardware AES-128 ECB & RFC 4493 CMAC ---

const AES_SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76, 0xca, 0x82, 0xc9,
    0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0, 0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f,
    0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15, 0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07,
    0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75, 0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3,
    0x29, 0xe3, 0x2f, 0x84, 0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58,
    0xcf, 0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8, 0x51, 0xa3,
    0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2, 0xcd, 0x0c, 0x13, 0xec, 0x5f,
    0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73, 0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88,
    0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb, 0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac,
    0x62, 0x91, 0x95, 0xe4, 0x79, 0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a,
    0xae, 0x08, 0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a, 0x70,
    0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e, 0xe1, 0xf8, 0x98, 0x11,
    0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf, 0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42,
    0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

#[inline(always)]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ if x & 0x80 != 0 { 0x1b } else { 0 }
}

/// On-the-fly FIPS 197 AES-128 fallback avoiding a 176-byte expanded key schedule on the stack.
#[cold]
#[inline(never)]
fn software_encrypt_block(key: &[u8; 16], block: &mut [u8; 16]) {
    let mut rk = *key;
    for i in 0..16 {
        block[i] ^= rk[i];
    }

    let mut rcon = 0x01u8;
    for round in 1..=10 {
        for b in block.iter_mut() {
            *b = AES_SBOX[*b as usize];
        }
        let t = block[1];
        block[1] = block[5];
        block[5] = block[9];
        block[9] = block[13];
        block[13] = t;

        block.swap(2, 10);
        block.swap(6, 14);

        let t = block[15];
        block[15] = block[11];
        block[11] = block[7];
        block[7] = block[3];
        block[3] = t;

        if round < 10 {
            for c in 0..4 {
                let i = c * 4;
                let (s0, s1, s2, s3) = (block[i], block[i + 1], block[i + 2], block[i + 3]);
                let all = s0 ^ s1 ^ s2 ^ s3;
                block[i] ^= all ^ xtime(s0 ^ s1);
                block[i + 1] ^= all ^ xtime(s1 ^ s2);
                block[i + 2] ^= all ^ xtime(s2 ^ s3);
                block[i + 3] ^= all ^ xtime(s3 ^ s0);
            }
        }

        rk[0] ^= AES_SBOX[rk[13] as usize] ^ rcon;
        rk[1] ^= AES_SBOX[rk[14] as usize];
        rk[2] ^= AES_SBOX[rk[15] as usize];
        rk[3] ^= AES_SBOX[rk[12] as usize];
        for i in 4..16 {
            rk[i] ^= rk[i - 4];
        }
        rcon = xtime(rcon);

        for i in 0..16 {
            block[i] ^= rk[i];
        }
    }
}

fn encrypt_block(key: &[u8; 16], block: &mut [u8; 16]) {
    // Host polls only run while the radio is stopped; reload the key each call
    // because RF events can displace the shared AES registers between polls.
    if Ch592Aes::new(key).encrypt_block(block).is_ok() {
        return;
    }
    software_encrypt_block(key, block);
}

struct EcbDriver;

impl Aes128Ecb for EcbDriver {
    type Context = [u8; 16];

    fn init(key: &[u8; 16]) -> Self::Context {
        *key
    }

    fn encrypt_block(ctx: &Self::Context, block: &mut [u8; 16]) {
        encrypt_block(ctx, block);
    }

    fn decrypt_block(_ctx: &Self::Context, _block: &mut [u8; 16]) {
        panic!("AES-128 ECB decryption is not used by BLE SMP");
    }

    fn encrypt_blocks(ctx: &Self::Context, blocks: InOutBuf<'_, '_, u8>) {
        let out = blocks.into_out_with_copied_in();
        for block in out.as_chunks_mut::<16>().0 {
            encrypt_block(ctx, block);
        }
    }

    fn decrypt_blocks(_ctx: &Self::Context, _blocks: InOutBuf<'_, '_, u8>) {
        panic!("AES-128 ECB decryption is not used by BLE SMP");
    }
}

embassy_crypto::aes128_ecb_impl!(EcbDriver);

fn dbl_in_place(block: &mut [u8; 16]) {
    let msb = block[0] & 0x80 != 0;
    let mut carry = 0u8;
    for i in (0..16).rev() {
        let next = block[i] >> 7;
        block[i] = (block[i] << 1) | carry;
        carry = next;
    }
    if msb {
        block[15] ^= 0x87;
    }
}

#[derive(Clone)]
struct CmacState {
    key: [u8; 16],
    state: [u8; 16],
    buf: [u8; 16],
    buf_len: u8,
}

impl CmacState {
    fn new(key: &[u8; 16]) -> Self {
        Self {
            key: *key,
            state: [0; 16],
            buf: [0; 16],
            buf_len: 0,
        }
    }

    fn reset(&mut self) {
        self.state = [0; 16];
        self.buf = [0; 16];
        self.buf_len = 0;
    }

    fn absorb_buf(&mut self) {
        for i in 0..16 {
            self.state[i] ^= self.buf[i];
        }
        encrypt_block(&self.key, &mut self.state);
        self.buf_len = 0;
    }

    fn update(&mut self, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.buf_len == 16 {
            self.absorb_buf();
        }
        if self.buf_len > 0 {
            let start = usize::from(self.buf_len);
            let take = (16 - start).min(data.len());
            self.buf[start..start + take].copy_from_slice(&data[..take]);
            self.buf_len += take as u8;
            data = &data[take..];
            if data.is_empty() {
                return;
            }
            self.absorb_buf();
        }
        while data.len() > 16 {
            for i in 0..16 {
                self.state[i] ^= data[i];
            }
            encrypt_block(&self.key, &mut self.state);
            data = &data[16..];
        }
        self.buf[..data.len()].copy_from_slice(data);
        self.buf_len = data.len() as u8;
    }

    fn finalize(&mut self, out: &mut [u8; 16]) {
        let mut subkey = [0u8; 16];
        encrypt_block(&self.key, &mut subkey);
        dbl_in_place(&mut subkey);
        let len = usize::from(self.buf_len);
        if len < 16 {
            dbl_in_place(&mut subkey);
            self.buf[len] = 0x80;
            self.buf[len + 1..].fill(0);
        }
        for i in 0..16 {
            out[i] = self.state[i] ^ self.buf[i] ^ subkey[i];
        }
        encrypt_block(&self.key, out);
    }
}

struct CmacDriver;

impl Aes128Cmac for CmacDriver {
    type Context = CmacState;

    fn init(key: &[u8; 16]) -> Self::Context {
        CmacState::new(key)
    }

    fn update(ctx: &mut Self::Context, data: &[u8]) {
        ctx.update(data);
    }

    fn finalize(mut ctx: Self::Context, out: &mut [u8; 16]) {
        ctx.finalize(out);
    }

    fn finalize_reset(ctx: &mut Self::Context, out: &mut [u8; 16]) {
        ctx.finalize(out);
        ctx.reset();
    }

    fn reset(ctx: &mut Self::Context) {
        ctx.reset();
    }
}

embassy_crypto::aes128_cmac_impl!(CmacDriver);
