# WCH CH582 dual-mode USB + BLE example

This example runs RMK with dual-mode **USB 2.0 Full-Speed + BLE** on the WCH CH582 (QingKe V4A / `riscv32imac`, 448 KiB CodeFlash, 32 KiB DataFlash, 32 KiB SRAM) using [`ch32-rs/wchble`](https://github.com/ch32-rs/wchble) (`ch583` backend) and `ch5xx-metapac`.

## Hardware wiring

Default 2x2 diode matrix pins in `src/main.rs` (avoiding the SWD debug pads `PA13`/`PA14`):

- Rows (input with pull-down): `PA4`, `PA5`
- Columns (output): `PB4`, `PB7`
- USB D-/D+: built-in `USB` peripheral (`PB10`/`PB11`)

Persistent storage (BLE bond, active profile, and preferred connection type) uses the internal 32 KiB DataFlash (`0x0007_0000..0x0007_8000`) through `wchble::rf::family::ch583::Ch583DataFlash`, so reflashing CodeFlash preserves pairing state.

## Building

```shell
cd examples/use_rust/ch582_ble
cargo build --release
```

To flash with WCH-Link / `probe-rs`:

```shell
cargo run --release
```

## Memory budget (release build, cross-compiled)

Measured on `riscv32imac-unknown-none-elf` with `opt-level = "z"`, `lto = "fat"`, `small-ram-highcode`, and `ll-packet-128`, combining `rmk#1696`, `HaoboGu/wchble@wch-ble-all` (`#137` + `#138` + review fixes), `HaoboGu/embassy@wch-ble-all` (`#7924` + `#7923`), and `HaoboGu/trouble@wch-ble-all` (`#766` + `#7` + `#8`):

- Flash (`.init` + `.highcode` + `.highcode_mem` + `.text` + `.rodata` + `.data`): **273,506 B / 458,752 B (59.6%)**
- Static RAM (`.highcode` + `.highcode_mem` + `.data` + `.bss`): **13,128 B / 32,768 B (40.1%)**
- `main` persistent frame: **10,400 B** (`Static + main` = **23,528 B**, leaving **9,240 B** transient stack below `main`)
- One-time startup peak (`Server::new_keyboard` 4,848 B): **29,176 B / 32,768 B (+3,592 B margin)**
- Runtime LESC pairing peak (`RxRunner` / `Pairing` / ECDH): **26,584 B / 32,768 B (+6,184 B margin)**

> Note: `app.as_mut().poll(&mut cx)` runs `Server::new_keyboard` once during startup before `run_peripheral` begins; the static call-tree upper bound above conservatively includes `run_peripheral`'s wrapper frames.

## Architecture & upstream integration notes

- **Zero chip special-casing in `rmk` core**: `rmk` is used with standard `features = ["_ble"]` (USB enabled). All CH582-specific glue lives in this board crate:
  - `src/ble.rs`:
    - Uses `wchble::hci::SoftController` directly (`ch32-rs/wchble#137` zero-buffer `WriteHostFuture` with producer-time `LinkKey` capture and single non-generic `poll_write_host_bytes` leaf; no boot `LE Rand` intercept needed after RMK `#1711`).
    - Registers `p256-min`'s built-in `embassy-crypto` P-256 ECDH driver (`features = ["embassy-crypto"]`), a ChaCha20 DRBG for `embassy-crypto`'s `Rng` (seeded from hardware ADC + temperature noise), and CH582's RF-block hardware AES engine (`Ch583Aes`, with a low-stack on-the-fly FIPS 197 fallback) for AES-128 ECB (`encrypt_block`/`decrypt_block`, `embassy#7924`) and RFC 4493 CMAC (`finalize_reset`, `embassy#7923`).
  - `src/usb.rs`: cooperative polled `embassy-usb-driver 0.3` driver for `pac::USB` mirroring `ch32-rs/ch5xx-hal#28` plus its review fixes (`&'static mut [u8]` 155 B DMA arena via `usb::buffer_size(&[8, 16], 1)`, bidirectional EP1–EP3 split `[RX 64 B | TX <= 64 B]` DMA, explicit `Ep0State` + `ep0_generation` + `UIS_SETUP_ACT` protection, per-endpoint `in_generation` against `CLEAR_FEATURE(ENDPOINT_HALT)` stalls, and fast zero-CS idle `poll_hardware()`), keeping USB off NVIC IRQs so it never preempts `wchble`'s 150 µs BLE `T_IFS` turnaround windows.
  - `src/board.rs`: division-free SysTick clock using `wchble::time::{ExtendingTicks, TickRate}`, GPIO matrix pins, ADC/temperature entropy seeding, and DataFlash driver.
- **Why `ch5xx-metapac` instead of `ch5xx-hal`**: `ch5xx-hal/build.rs` currently reads `../ch5xx-data/data/chips/{CHIP}.yaml` from a sibling repository checkout, and `ch5xx-hal#28` targets `embassy-usb-driver 0.2.2` while RMK uses `0.3`. Once `ch5xx-hal` resolves chip metadata from `ch5xx-metapac` and bumps `embassy-usb-driver` to `0.3`, `src/board.rs` and `src/usb.rs` can switch directly to `ch5xx-hal`.
- `keyboard.toml` and `.cargo/config.toml` tune RMK capacities (zero unused combo/fork/morse/macro slots, `max_active_stickies = 1`, `num_ble_profiles = 1`), `CLIENT_ATT_TABLE_SIZE` (`36` for 5 CCCDs), and Trouble Host's packet pool (`4 × 128 B`). Raise combo/fork/morse/macro capacities in `keyboard.toml` if your keymap uses them.
- Single-poll `p256-min` key agreement takes ~476 ms on CH582 (per upstream `wchble`), which can trip hosts with aggressive initial supervision timeouts (such as Linux BlueZ's 420 ms default).
- This example has been cross-compiled, Clippy-checked, and statically Flash/SRAM/call-stack audited, not yet validated on physical CH582 hardware.
