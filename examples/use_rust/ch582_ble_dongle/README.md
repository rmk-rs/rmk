# WCH CH582 USB + BLE Dongle example

This example runs RMK's **USB 2.0 Full-Speed + BLE Central Dongle** (`rmk::dongle::{Dongle, DongleRouter}`) on the WCH CH582 (QingKe V4A / `riscv32imac`, 448 KiB CodeFlash, 32 KiB DataFlash, 32 KiB SRAM) using [`ch32-rs/wchble#138`](https://github.com/ch32-rs/wchble/pull/138) (`CentralRunner` + `CentralResources` + Central `0x2019` LTK derivation) and `ch5xx-metapac`.

## Hardware

- USB D-/D+: built-in `USB` peripheral (`PB10`/`PB11`)
- No key matrix is required; the dongle connects to a bonded RMK BLE peripheral keyboard over BLE Central and forwards HID (and optionally Vial) reports over USB.
- Persistent storage (the single bonded peripheral key) uses the internal 32 KiB DataFlash (`0x0007_0000..0x0007_8000`) via `rmk::storage::new_storage_without_keymap` (4 × 1 KiB logical sectors).

## Building

HID-only (default):

```shell
cd examples/use_rust/ch582_ble_dongle
cargo build --release
```

With Vial GATT/USB relay enabled (uses bidirectional EP1–EP3 on CH582):

```shell
cd examples/use_rust/ch582_ble_dongle
cargo build --release --features vial
```

## Memory budget (release build, cross-compiled)

Measured on `riscv32imac-unknown-none-elf` with `opt-level = "z"`, `lto = "fat"`, `small-ram-highcode`, and `ll-packet-128`, combining `rmk#1696`, `HaoboGu/wchble@wch-ble-all` (`#137` + `#138` + review fixes), `HaoboGu/embassy@wch-ble-all` (`#7924` + `#7923`), and `HaoboGu/trouble@wch-ble-all` (`#766` + `#7` + `#8`):

| Metric | HID-only (default) | With `--features vial` | Limit |
| :--- | ---: | ---: | ---: |
| Flash (`.init`+`.highcode*`+`.text`+`.rodata`+`.data`) | **247,362 B (53.9%)** | **251,762 B (54.9%)** | 458,752 B |
| Static RAM (`.highcode*`+`.data`+`.bss`) | **12,624 B (38.5%)** | **12,772 B (39.0%)** | 32,768 B |
| `main` persistent frame | **9,520 B** | **10,432 B** | — |
| Static + `main` (transient stack budget below `main`) | **22,144 B** (10,624 B free) | **23,204 B** (9,564 B free) | 32,768 B |
| Worst-case static call-tree peak (`run_connection` + HCI) | **28,352 B (+4,416 B margin)** | **30,580 B (+2,188 B margin)** | 32,768 B |

## Architecture & upstream integration notes

- **Zero chip special-casing in `rmk` core**: uses `rmk` with `features = ["_ble", "dongle"]` (plus optional `vial`) and shares `src/{ble,board,usb}.rs` directly with `examples/use_rust/ch582_ble`.
- **Bidirectional USBFS endpoints for Vial**: CH582 only has 3 non-EP0 USBFS endpoints (`EP1`–`EP3`). The polled USB driver (`ch582_ble/src/usb.rs`, mirroring `ch32-rs/ch5xx-hal#28` plus its review fixes) packs IN + OUT on the same endpoint number using WCH USBFS's split `[RX 64 B | TX <= 64 B]` DMA layout, allowing keyboard IN/OUT + composite HID IN + Vial IN/OUT to fit in 251 B of endpoint DMA (`usb::buffer_size(&[8, 16, 32], 2)`).
- **Combined upstream fork branches**: temporarily pins `HaoboGu/wchble@wch-ble-all` (`#137` + `#138` + scan idle & producer-scope review fixes), `HaoboGu/embassy@wch-ble-all` (`#7924` + `#7923`), and `HaoboGu/trouble@wch-ble-all` (`#766` + `#7` + `#8`) until those upstream PRs merge.
- This example has been cross-compiled, Clippy-checked, and statically Flash/SRAM/call-stack audited, not yet validated on physical CH582 hardware.
