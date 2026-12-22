# Custom fonts

MarigoldOS supports up to 8 optional custom reader typefaces on the SD card.
You can't copy a raw TTF or OTF file to the device. Each font family has to be
converted into MarigoldOS' bounded `.FNT` (`X4FT`) format first.

Once one or more valid `.FNT` font packs are installed under `/XTEINK/FONTS/`,
Settings cycles through Literata, Merriweather, and every installed custom
typeface by the display name stored in each pack. Without any valid packs,
Settings looks the same as before.

## Install custom fonts

### Option A: Browser Font Studio (zero install)

1. Open the [Custom Font Studio](https://jon-vii.github.io/marigold-os/fonts.html)
   (also linked as **Font studio** in the header of the MarigoldOS website).
2. Drop your `.ttf` or `.otf` files (Regular is required; Italic, Bold, and
   Bold Italic are optional). Everything runs locally in WebAssembly; your
   font files never leave your browser.
3. Enter a display name and adjust the upright (`128`) and italic (`104`)
   ink thresholds while inspecting the live 1-bit e-ink preview at 19, 22,
   and 26 px on either X4 or X3 panel geometry.
4. Click **Download .FNT pack**, then copy the `.FNT` file to `/XTEINK/FONTS/`
   on your SD card (or upload it over Wireless) and select it in
   **Settings → Typeface**.

### Option B: Local CLI converter

1. Pick the font files you want to use. You need a regular TTF/OTF face;
   italic, bold, and bold italic faces are optional.
2. Build a `.FNT` pack from a checkout of this repo:

   ```sh
   uv run --script tools/build_font_pack.py build \
     --regular path/to/Regular.ttf \
     --italic path/to/Italic.ttf \
     --bold path/to/Bold.ttf \
     --bold-italic path/to/BoldItalic.ttf \
     --name "My Typeface" \
     --out MYFONT.FNT
   ```

   For a regular-only font:

   ```sh
   uv run --script tools/build_font_pack.py build \
     --regular path/to/Regular.ttf \
     --name "My Typeface" \
     --out MYFONT.FNT
   ```

   By default, upright faces rasterize at coverage threshold `128`, while
   supplied italic and bold-italic faces rasterize at `104` (matching built-in
   Literata italics so thin slanted stems don't break into 1-px hairlines).
   Override either with `--threshold` or `--italic-threshold` (`0..=255`).

   The converter runs through [uv](https://docs.astral.sh/uv/). The script
   declares its own pinned Pillow, which `uv run --script` fetches the first
   time you run it, so you don't need a virtualenv or `pip install`. On macOS
   and Linux you can also run `tools/build_font_pack.py` directly.
3. Copy one or more `.FNT` files to the SD card:

   ```text
   /XTEINK/FONTS/CUSTOM.FNT
   /XTEINK/FONTS/BOOKERLY.FNT
   /XTEINK/FONTS/CHARTER.FNT
   ```

   Create the `XTEINK/FONTS` directories if they do not exist. A lone
   `/XTEINK/FONTS/CUSTOM.FNT` continues to work identically.
4. Eject the SD card, insert it into the reader, and reboot.
5. Open Settings and cycle Typeface to pick any installed custom typeface by
   name.

If you replace a `.FNT` pack with a different font or switch between two custom
fonts, books rebuild their page cache the next time you open them. Font metrics
and kerning affect line breaks and page counts, so this is expected.

## Current limits

- Up to 8 valid `.FNT` packs in `/XTEINK/FONTS/` are loaded (sorted
  deterministically by display name).
- Raw `.ttf` and `.otf` files on the SD card are ignored.
- Missing styles fall back to the closest supplied face while building the pack.
- Only install fonts you have the right to use.

## Developer compile-in path

Firmware developers can also compile a custom pack into a firmware build.
That's useful for experiments, demos, or hardware batches that should ship with
a specific custom typeface without depending on a file on the SD card.

```sh
uv run --script tools/build_font_pack.py build \
  --regular path/to/Regular.ttf \
  --italic path/to/Italic.ttf \
  --bold path/to/Bold.ttf \
  --bold-italic path/to/BoldItalic.ttf \
  --name "My Typeface" \
  --out target/fonts/CUSTOM.FNT

uv run --script tools/font_pack_to_rust.py \
  target/fonts/CUSTOM.FNT \
  --out display/src/custom_generated.rs

tools/cargo.sh build --release --features builtin-custom-font
```

In normal builds `display/src/custom_generated.rs` is a tracked placeholder,
there so workspace tooling can resolve the optional module. Replace it with the
generated file before you enable `builtin-custom-font`. With the feature on, the
compiled-in custom font takes precedence over `.FNT` packs on the SD card.

`font_pack_to_rust.py` writes the pack into the same compact tables as the
built-in faces (see `display::font::BitmapFont`). A pack doesn't record which
slots are the face's missing-glyph box, so every slot keeps its own entry;
identical glyph bitmaps are still stored once.
