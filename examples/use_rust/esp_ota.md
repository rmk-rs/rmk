# Rynk BLE OTA on ESP

These examples use unencrypted 4 MiB boards with an ESP-IDF bootloader and
[two OTA slots](esp_ota.csv). Back up the board before changing the partition
table. A factory-only layout cannot receive these updates. Rollback requires
a rollback-enabled bootloader.

1. Build the initial application using the [C6](esp32c6_ble/README.md#rynk-ble-ota)
   or [H2](esp32h2_ble/README.md#rynk-ble-ota) instructions. Install it in
   `ota_0` with empty OTA metadata. The `rmk` partition stores settings and bonds.
2. Pair the keyboard. Build a different application image with the same package
   name. The [adapter](esp_ota.rs) checks the chip ID and project name, so
   use distinct package names for different halves of a split keyboard.
3. From `rynk/`, run `cargo run --release -p rynk --example dfu -- ble 0 /path/to/app.bin`.
   Send only the application BIN. Hold matrix keys `(0,0)` and `(1,1)` when prompted.
   The tool checks the running CRC32 after reconnection.
