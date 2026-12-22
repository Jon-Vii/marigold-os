# MarigoldOS

MarigoldOS is a lightweight, open-source firmware for the Xteink X4 and X3 e-readers.

[![Flashing](https://img.shields.io/badge/Flashing-2b2b2b?style=flat)](docs/FLASHING.md)
[![Custom fonts](https://img.shields.io/badge/Custom_fonts-2b2b2b?style=flat)](docs/CUSTOM_FONTS.md)
[![Architecture](https://img.shields.io/badge/Architecture-2b2b2b?style=flat)](docs/ARCHITECTURE.md)
[![Development](https://img.shields.io/badge/Development-2b2b2b?style=flat)](docs/DEVELOPMENT.md)

![The MarigoldOS site showing the browser emulator home menu with Alice's Adventures in Wonderland selected](docs/home.png)

If you'd like to explore the OS without flashing a device,
[try the emulator](https://jon-vii.github.io/marigold-os/) in your browser. It
runs the firmware's own app and rendering code, compiled to WebAssembly, on a
simulated X4 or X3 e-ink display—drop in your own EPUB files to preview them, or
use the built-in Web Font Studio to convert `.TTF`/`.OTF` typefaces into `.FNT`
packs without installing anything.

## Features

### Reading
- EPUB 2 and 3 with publisher CSS styling, widow/orphan control, hanging punctuation, configurable margins, and each book's own table of contents (EPUB 3 nav, or NCX fallback) with paged Contents navigation
- PNG and baseline/progressive JPEG images with tone-mapped Atkinson dithering, including small images set inline with text
- Literata and Merriweather built in, plus multiple custom `.FNT` typefaces from `/XTEINK/FONTS/` with kerning and LRU glyph caching
- Books are paginated once and cached on SD with FAT seek checkpoints, so they reopen and wake quickly

### Library and sync
- Streamed catalog supporting large libraries, sorted with a top-4 recent/newly-added band above A–Z and paged scrolling to minimize e-ink ghosting
- Wireless Shelf over local Wi-Fi at `http://marigold.local` (mDNS) or LAN IP with an on-screen QR code: upload/delete EPUBs, custom `.FNT` fonts, and `.BIN` firmware images from your browser
- Direct hotspot transfer (`XTEINK-X4` / `XTEINK-X3`) with no router needed, plus a captive-portal onboarding flow with a join QR code when no Wi-Fi network is saved

## Development

Prerequisites: install Rust with `rustup`, then install the firmware target and
release-image tool:

```sh
rustup target add riscv32imc-unknown-none-elf
cargo install espflash
```

```sh
tools/cargo.sh run -p fw --release                              # build, flash, serial monitor
tools/cargo.sh test -p app-core -p proto --target aarch64-apple-darwin
cargo run --manifest-path tools/emulator/Cargo.toml --target aarch64-apple-darwin \
  --no-default-features -- --scenario fixtures/scenarios --check fixtures/golden
tools/bench/bench.py channel-stress --host                       # host bench
```

Only flashing needs the device on USB; the app logic, parsers, renderer, and
emulator all build and test on a plain host. `rust-toolchain.toml` pins the
compiler version.

[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) has the full check CI runs and how to
regenerate golden frames. Hardware bench runs live in
[`tools/bench`](tools/bench/README.md). Use short `page-turn` and
`sleep-sync` runs before trusting flashed builds after display, input, sleep,
reader rendering, SD/cache, or progress-write changes; use longer soak/storage
runs before risky merges or releases.

## Flashing

`cargo run` flashes over USB for development. To install without a toolchain,
from a built image or onto a unit that shipped with USB flashing disabled, use
the app and SD images published with each tagged release.
[docs/FLASHING.md](docs/FLASHING.md) covers the three ways in: the web flasher,
the SD card, and the in-app update from the card.

## Credits

- [Literata](https://github.com/googlefonts/literata) and [Merriweather](https://github.com/SorkinType/Merriweather) (both OFL) for the reading typefaces
- [The OpenX4 community SDK](https://github.com/open-x4-epaper/community-sdk) for panel addressing behavior
- [Crosspoint Reader](https://github.com/crosspoint-reader/crosspoint-reader) for the community reverse-engineering behind X3 device support

## License

MIT
