# WCH CH592 dual-mode USB + BLE example

> [!WARNING]
> **Runtime LESC fits in 26 KiB SRAM; startup GATT construction still exceeds 26 KiB.** With `rmk#1696`, `ch592-tifs`, `ll-packet-128`, `Ch592Aes`, `embassy#7924`+`#7923`, and `trouble#766`+`#7`+`#8`, the **runtime LESC pairing peak** is now **26,004 B / 26,624 B (+620 B positive margin)**. However, `Server::new_keyboard`'s one-time **4,848 B** stack frame during startup still peaks at **28,596 B (-1,972 B)**. Do not deploy on CH592 hardware until `trouble-host`'s `#[gatt_server]` / `AttributeTable` supports in-place initialization.

This example demonstrates dual-mode **USB 2.0 Full-Speed + BLE** RMK integration on the WCH CH592 (QingKe V4C / `riscv32imac`, 448 KiB CodeFlash, 32 KiB DataFlash, 26 KiB SRAM) using [`ch32-rs/wchble`](https://github.com/ch32-rs/wchble) (`ch592` backend) and `ch5xx-metapac`.

## Hardware wiring

Default 2x2 diode matrix pins in `src/main.rs` (avoiding the SWD debug pads `PA13`/`PA14`):

- Rows (input with pull-down): `PA4`, `PA5`
- Columns (output): `PB4`, `PB7`
- USB D-/D+: built-in `USB` peripheral (`PB10`/`PB11`)

Persistent storage uses the internal 32 KiB DataFlash (`0x0007_0000..0x0007_8000`) through the ISP592 serial flash engine.

## Building

```shell
cd examples/use_rust/ch592_ble
cargo build --release
```

## Memory budget (release build, cross-compiled)

Measured on `riscv32imac-unknown-none-elf` with `opt-level = "z"`, `lto = "fat"`, `qingke-rt/v4c`, `ch592-tifs`, and `ll-packet-128`, combining `rmk#1696`, `HaoboGu/wchble@wch-ble-all` (`#137` + `#138` + review fixes), `HaoboGu/embassy@wch-ble-all` (`#7924` + `#7923`), and `HaoboGu/trouble@wch-ble-all` (`#766` + `#7` + `#8`):

- Flash (`.init` + `.highcode` + `.highcode_mem` + `.text` + `.rodata` + `.data`): **275,214 B / 458,752 B (60.0%)**
- Static RAM (`.highcode` + `.highcode_mem` + `.data` + `.bss`): **12,580 B / 26,624 B (47.2%)**
- `main` persistent frame: **10,368 B** (`Static + main` = **22,948 B**, leaving **3,676 B** transient stack below `main`)
- Runtime LESC pairing peak (`RxRunner` / `Pairing` / ECDH): **26,004 B / 26,624 B (+620 B margin)**
- One-time startup peak (`Server::new_keyboard` 4,848 B): **28,596 B / 26,624 B (-1,972 B)**

## Architecture & upstream integration notes

- **Zero chip special-casing in `rmk` core**: `rmk` is used with standard `features = ["_ble"]` (USB enabled).
- **Updated for `ch32-rs/wchble#131`, `#132`, `#137`**:
  - Uses `ch592-tifs` + `ll-packet-128` for minimal `.highcode` RAM (3,016 B) and reduced Link Layer TX staging.
  - Uses `wchble::hci::SoftController` directly (`wchble#137`) and `wchble::rf::family::ch592::Ch592Aes` hardware AES for both Link Layer CCM encryption and `embassy-crypto` AES-128 ECB/CMAC.
  - Full `SCAN_REQ`/`SCAN_RSP` support is native on CH592 — no `FilterScan` HCI rewrite is needed.
  - Places `Ch592Radio` (`RADIO: StaticCell<wchble::rf::Backend>`) in static storage so `main()` avoids an extra 312 B radio struct copy.
- `src/usb.rs` provides the cooperative polled `embassy-usb-driver 0.3` driver for CH592's 8-endpoint USBFS (`ALLOC_ORDER = [1, 2, 3, 5, 6, 7, 4]`, software toggles across all endpoints with hardware `AUTO_TOG` disabled, `'static` 155 B DMA arena, `rx_busy`/`stalled_*`/`in_generation`/`out_generation` protection, and forgotten-bus quiesce), matching `ch32-rs/ch5xx-hal#28`.
- Uses `qingke`/`qingke-rt` `v4c` (matching `ch32-rs/ch5xx-hal#22`, QingKe V4C `CORECFGR = 0x1f`) and `ch5xx-hal`-aligned 60 MHz PLL + flash-timing setup (including CH592A QFN28 `0x53` flash timing).
- **Why `ch5xx-metapac` instead of `ch5xx-hal`**: `ch5xx-hal/build.rs` currently reads `../ch5xx-data/data/chips/{CHIP}.yaml` from a sibling repository checkout, and `ch5xx-hal#28` targets `embassy-usb-driver 0.2.2` while RMK uses `0.3`.
- Upstream `wchble#132` board-verified encrypted 244 B GATT on CH592; this RMK example has only been cross-compiled, Clippy-checked, and statically audited, not yet run on physical CH592 hardware.
