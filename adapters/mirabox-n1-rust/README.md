# Mirabox N1 Rust Full-Frame Adapter

Independent Hellgato `.hga` adapter for **Mirabox N1** (`6603:1000` and `0300:3007`) built directly on the open-source [`mirajazz`](https://github.com/4ndv/mirajazz) HID library — no proprietary Mirabox `transport.dll` is required.

Protocol and hardware mapping details are referenced from [`pomeo/opendeck-mirabox-n1`](https://github.com/pomeo/opendeck-mirabox-n1).

## Profiles

Because Elgato does not offer a single official Stream Deck model with both 15 LCD keys and a rotary knob, this worker supports two selectable profiles from the same executable:

1. **`--profile mk2` (`MiraboxN1-15Key-0.1.0.hga`)** — Emulates **Stream Deck MK.2** (`15 keys`, no `StreamDeck.exe` memory patch needed):
   - All 15 LCD keys (5×3 numpad grid, 108×104 JPEG each) map 1:1 to Stream Deck keys `0..14`.
   - Top 3 strip LCD slots (80×80 each) display the passive top regions of the composed canvas (e.g. screensaver).
   - Turning the physical knob adjusts N1 display brightness locally (`±5%`).
2. **`--profile plus` (`MiraboxN1-Plus-0.1.0.hga`)** — Emulates **Stream Deck +** (`10 keys` with Hellgato startup support, `dials`, `800×100` touch strip):
   - Top 10 LCD keys map to Stream Deck + keys `0..9`.
   - Extra Button A (`dial 0`), Extra Button B (`dial 1`), and Rotary Knob (`dial 2`, rotate + native press/release) map natively to Stream Deck + encoders.
   - Top 3 strip LCD slots (80×80 each) render Stream Deck + touch strip segments `0, 1, 2`.

## Build & Package (Windows x64)

```powershell
cargo test --manifest-path adapters/mirabox-n1-rust/Cargo.toml
cargo build --release --manifest-path adapters/mirabox-n1-rust/Cargo.toml
node scripts/stream-dog/pack-mirabox-n1.mjs
```

Generated `.hga` files are written to `dist/mirabox-n1/`:
- `MiraboxN1-15Key-0.1.0.hga`
- `MiraboxN1-Plus-0.1.0.hga`

Install either or both inside **Stream Dog → Adapter Management → Add `.hga`**.

## Hardware Notes

- Switches N1 out of its built-in numpad layer into PC image mode (`set_mode(3)`) on open.
- Sends periodic `keep_alive()` pings every 2 seconds and detects host suspend/resume (≥30s wall-clock gap) so Hellgato cleanly reconnects and re-initializes the device.
- Uses per-tile SHA-256 diff caching so only changed keys/strip slots are transmitted over USB per frame.
- Close the official StreamDock software before connecting so Windows HID access does not conflict.
