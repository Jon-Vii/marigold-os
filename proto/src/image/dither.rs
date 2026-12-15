//! Perceptual tone-mapped Atkinson and Floyd–Steinberg dithering from gray rows
//! to the panel's 1 bpp.
//!
//! Images are dithered once, when they are decoded, and the bits are stored,
//! so every draw of a page shows the same pattern. Rows alternate direction
//! (serpentine scanning), which keeps the diffused error from streaking to
//! one side. Output rows are packed like the framebuffer (`display/src/fb.rs`):
//! most significant bit leftmost, 1 = white, 0 = black, and the padding bits
//! after the last pixel white.
//!
//! Before error diffusion, gray levels pass through a 256-byte perceptual
//! tone-curve LUT ([`tone_map`]) stored in flash (0 B static RAM). On 1-bpp
//! e-ink, black-capsule dot gain darkens halftones and crushes shadow detail,
//! while scanned illustrations carry an off-white paper tone that raw error
//! diffusion would turn into sparse black dots. The curve lifts shadows and
//! midtones against dot gain, preserves light highlight gradation below
//! [`WHITE_POINT`], and clips [`WHITE_POINT`] and everything lighter to pure
//! white.
//!
//! The default algorithm is **serpentine Atkinson dithering** paired with a
//! mild, zero-RAM 3-tap horizontal sharpening pass (`[-1/8, 10/8, -1/8]` after
//! tone mapping). Atkinson diffuses 6/8 of the quantization error equally to
//! six neighbours across two rows (`(x+1,y)`, `(x+2,y)`, `(x-1,y+1)`,
//! `(x,y+1)`, `(x+1,y+1)`, `(x,y+2)`), which keeps highlights cleaner, reduces
//! e-ink ghosting speckle, and produces crisper engravings and book plates.
//! Because each pixel's `y+2` contribution lands directly in the cell just read
//! from row `y`, Atkinson reuses the same two `i16` error rows as
//! Floyd–Steinberg—requiring zero extra scratch bytes.
//!
//! [`DitherMode::FloydSteinberg`] remains available for callers or tests that
//! want full-error (16/16) diffusion.

/// The gray level, and every lighter one, that dithers to pure white.
/// Chosen on Rackham's plates for *Alice*: 255 left paper dots, 240 gives
/// clean backgrounds with the faintest hatching intact, 224 starts to thin it.
pub const WHITE_POINT: u8 = 240;

/// Perceptual 1-bpp e-ink tone-curve LUT: maps raw 8-bit sRGB/BT.601 luma
/// (`0..=255`) to dot-gain-compensated target level (`0..=255`).
///
/// Curve for `0 < g < WHITE_POINT` (`t = g / 240`):
/// `round(255 * (0.86 * t^0.76 + 0.14 * t^4.0))`
/// - `0` stays `0` (solid black ink stays black).
/// - Shadows and midtones lift against e-ink black-capsule dot gain (`40 -> 56`,
///   `128 -> 139`).
/// - Highlights below `WHITE_POINT` keep delicate stipple under Atkinson's
///   natural contrast (`200 -> 208`) before cleanly clipping to `255` at
///   `WHITE_POINT` (`240`).
///
/// A named `static`, not an inline `const`, so it stays in flash `.rodata`
/// rather than ESP32-C3 merged RAM constant pools.
static TONE_LUT: [u8; 256] = [
    0, 3, 6, 8, 10, 12, 13, 15, 17, 18, 20, 21, 23, 24, 25, 27, 28, 29, 31, 32, 33, 34, 36, 37, 38,
    39, 41, 42, 43, 44, 45, 46, 47, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 63, 64, 65,
    66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 80, 81, 82, 83, 84, 85, 86, 87, 88,
    89, 90, 91, 92, 93, 94, 95, 96, 97, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 107,
    108, 109, 110, 111, 112, 113, 114, 115, 116, 117, 117, 118, 119, 120, 121, 122, 123, 124, 125,
    125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 134, 135, 136, 137, 138, 139, 140, 141, 142,
    142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 152, 153, 154, 155, 156, 157, 158, 159,
    160, 161, 162, 163, 164, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177,
    178, 179, 180, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196,
    197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 214, 215, 216,
    217, 218, 219, 220, 221, 222, 224, 225, 226, 227, 228, 229, 230, 232, 233, 234, 235, 236, 238,
    239, 240, 241, 242, 244, 245, 246, 247, 249, 250, 251, 252, 254, 255, 255, 255, 255, 255, 255,
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
];

/// Maps an 8-bit luma value through the perceptual e-ink tone curve.
#[inline(always)]
pub fn tone_map(luma: u8) -> u8 {
    TONE_LUT[usize::from(luma)]
}

/// Error-diffusion kernel used by [`Ditherer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DitherMode {
    /// Serpentine Atkinson (6/8 error diffused over 6 neighbours across 2 rows):
    /// cleaner highlights, crisper engravings, less e-ink ghosting.
    #[default]
    Atkinson,
    /// Serpentine Floyd–Steinberg (16/16 error diffused over 4 neighbours).
    FloydSteinberg,
}

/// Why a [`Ditherer`] refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DitherError {
    /// The width is zero.
    BadWidth,
    /// The scratch is smaller than [`Ditherer::scratch_bytes`].
    ScratchTooSmall,
    /// A luma row is not exactly the width, or the output is too short.
    BadRow,
}

/// Dithers a stream of gray rows, top to bottom, into packed 1 bpp rows.
pub struct Ditherer<'a> {
    /// Two rows of `width + 2` cells: the error arriving at the current row
    /// and the error being pushed to the next. They swap roles every row.
    /// In Atkinson mode, reading `above[x + 1]` immediately frees that cell to
    /// hold `(x, y + 2)`'s error for two rows down.
    cells: &'a mut [i16],
    width: usize,
    row: u32,
    mode: DitherMode,
    sharpen: bool,
}

impl<'a> Ditherer<'a> {
    /// Scratch bytes a ditherer of `width` pixels needs: two error rows of
    /// `width + 2` cells at two bytes each, plus a byte to align them.
    /// Both [`DitherMode::Atkinson`] and [`DitherMode::FloydSteinberg`] fit in
    /// this exact budget.
    pub const fn scratch_bytes(width: u32) -> usize {
        1 + 4 * (width as usize + 2)
    }

    /// Bytes in one packed output row.
    pub const fn packed_len(width: u32) -> usize {
        (width as usize).div_ceil(8)
    }

    /// A ditherer for rows of `width` pixels using the default perceptual
    /// pipeline ([`DitherMode::Atkinson`] with mild 3-tap horizontal
    /// sharpening). Clears the error rows it carves from `scratch`, so the
    /// scratch may hold anything.
    pub fn new(scratch: &'a mut [u8], width: u32) -> Result<Self, DitherError> {
        Self::with_mode(scratch, width, DitherMode::Atkinson)
    }

    /// A ditherer with an explicit [`DitherMode`]. Atkinson enables mild
    /// 3-tap horizontal sharpening by default to keep fine engraving lines
    /// crisp; Floyd–Steinberg defaults to unsharpened. Override with
    /// [`Ditherer::with_sharpen`].
    pub fn with_mode(
        scratch: &'a mut [u8],
        width: u32,
        mode: DitherMode,
    ) -> Result<Self, DitherError> {
        if width == 0 {
            return Err(DitherError::BadWidth);
        }
        if scratch.len() < Self::scratch_bytes(width) {
            return Err(DitherError::ScratchTooSmall);
        }
        let count = 2 * (width as usize + 2);
        let (_, aligned, _) = bytemuck::pod_align_to_mut::<u8, i16>(scratch);
        let cells = aligned
            .get_mut(..count)
            .ok_or(DitherError::ScratchTooSmall)?;
        cells.fill(0);
        Ok(Self {
            cells,
            width: width as usize,
            row: 0,
            mode,
            sharpen: matches!(mode, DitherMode::Atkinson),
        })
    }

    /// Enables or disables the mild 3-tap horizontal sharpening pass applied
    /// after [`tone_map`] and before error diffusion.
    pub fn with_sharpen(mut self, sharpen: bool) -> Self {
        self.sharpen = sharpen;
        self
    }

    /// Dithers the next row. `luma` holds exactly the width in bytes; the
    /// packed row goes to the first [`Ditherer::packed_len`] bytes of `out`.
    pub fn row(&mut self, luma: &[u8], out: &mut [u8]) -> Result<(), DitherError> {
        let width = self.width;
        if luma.len() != width {
            return Err(DitherError::BadRow);
        }
        let out = out
            .get_mut(..width.div_ceil(8))
            .ok_or(DitherError::BadRow)?;
        // `with_mode` carved exactly two rows, so this always splits.
        let Some((first, second)) = self.cells.split_at_mut_checked(width + 2) else {
            return Err(DitherError::ScratchTooSmall);
        };
        let even = self.row & 1 == 0;
        match (self.mode, even) {
            (DitherMode::Atkinson, true) => {
                atkinson_rightward(luma, first, second, out, self.sharpen);
            }
            (DitherMode::Atkinson, false) => {
                atkinson_leftward(luma, second, first, out, self.sharpen);
            }
            (DitherMode::FloydSteinberg, true) => {
                fs_rightward(luma, first, second, out, self.sharpen);
            }
            (DitherMode::FloydSteinberg, false) => {
                fs_leftward(luma, second, first, out, self.sharpen);
            }
        }
        self.row = self.row.wrapping_add(1);
        Ok(())
    }
}

/// Target gray level for pixel `x` in `luma`: tone-mapped, and optionally
/// sharpened with a mild 3-tap horizontal unsharp kernel (`[-1/8, 10/8, -1/8]`).
/// Applied after `tone_map` so pure black (`0`), uniform grays, and paper white
/// (`>= WHITE_POINT`) are invariant.
#[inline(always)]
fn sample_level(luma: &[u8], x: usize, sharpen: bool) -> i32 {
    let center = i32::from(tone_map(luma[x]));
    if !sharpen || luma.len() < 2 {
        return center;
    }
    let left = i32::from(tone_map(luma[x.saturating_sub(1)]));
    let right = i32::from(tone_map(luma[(x + 1).min(luma.len() - 1)]));
    let detail = (2 * center - left - right) / 8;
    (center + detail).clamp(0, 255)
}

/// One pixel of Atkinson error diffusion. `incoming` is the cell's error from
/// the two rows above and `carry` the share from the two previous pixels in
/// this row, both in eighths. Returns whether the pixel is white and its error.
#[inline(always)]
fn quantize_atkinson(level: i32, incoming: i16, carry: i32) -> (bool, i32) {
    let value = level + ((i32::from(incoming) + carry + 4) >> 3);
    let white = value >= 128;
    (white, if white { value - 255 } else { value })
}

/// Serpentine Atkinson left to right.
///
/// Pixel `x` reads `above[x + 1]` and immediately overwrites it with `e`, which
/// becomes `(x, y + 2)`'s share after the two rows swap. Meanwhile `below`
/// already holds row `y - 1`'s `y + 2` shares, so this row accumulates into
/// `below[1..=width]` using `here` and `ahead` registers (touching each cell
/// once) and clears the two padding ends so they never drift.
fn atkinson_rightward(
    luma: &[u8],
    above: &mut [i16],
    below: &mut [i16],
    out: &mut [u8],
    sharpen: bool,
) {
    let width = luma.len();
    let (Some(incoming), Some((finished, tail))) =
        (above.get_mut(1..=width), below.split_at_mut_checked(width))
    else {
        return;
    };
    let mut outs = out.iter_mut();
    let (mut carry1, mut carry2) = (0i32, 0i32);
    let (mut here, mut ahead) = (0i32, 0i32);
    let mut bits = 0u32;
    for (x, (above_cell, below_cell)) in incoming.iter_mut().zip(finished.iter_mut()).enumerate() {
        let level = sample_level(luma, x, sharpen);
        let (white, e) = quantize_atkinson(level, *above_cell, carry1);
        *above_cell = e as i16;
        *below_cell = below_cell.wrapping_add((here + e) as i16);
        here = ahead + e;
        ahead = e;
        carry1 = carry2 + e;
        carry2 = e;
        bits = (bits << 1) | u32::from(white);
        if x & 7 == 7 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let Some(left_pad) = finished.first_mut() {
        *left_pad = 0;
    }
    if let [below_last, right_pad, ..] = tail {
        *below_last = below_last.wrapping_add(here as i16);
        *right_pad = 0;
    }
    let partial = width & 7;
    if partial != 0 {
        let pad = 8 - partial;
        if let Some(byte) = outs.next() {
            *byte = ((bits << pad) | ((1 << pad) - 1)) as u8;
        }
    }
}

/// Serpentine Atkinson right to left: the mirror image of
/// [`atkinson_rightward`].
fn atkinson_leftward(
    luma: &[u8],
    above: &mut [i16],
    below: &mut [i16],
    out: &mut [u8],
    sharpen: bool,
) {
    let width = luma.len();
    let (Some(incoming), Some((head, finished))) =
        (above.get_mut(1..=width), below.split_at_mut_checked(2))
    else {
        return;
    };
    let mut outs = out.iter_mut().rev();
    let (mut carry1, mut carry2) = (0i32, 0i32);
    let (mut here, mut ahead) = (0i32, 0i32);
    let mut bits = match width & 7 {
        0 => 0,
        partial => 0xFFu32 >> partial,
    };
    for (x, (above_cell, below_cell)) in incoming
        .iter_mut()
        .zip(finished.iter_mut())
        .enumerate()
        .rev()
    {
        let level = sample_level(luma, x, sharpen);
        let (white, e) = quantize_atkinson(level, *above_cell, carry1);
        *above_cell = e as i16;
        *below_cell = below_cell.wrapping_add((here + e) as i16);
        here = ahead + e;
        ahead = e;
        carry1 = carry2 + e;
        carry2 = e;
        bits |= u32::from(white) << (7 - (x & 7));
        if x & 7 == 0 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let Some(right_pad) = finished.last_mut() {
        *right_pad = 0;
    }
    if let [left_pad, below_first] = head {
        *below_first = below_first.wrapping_add(here as i16);
        *left_pad = 0;
    }
}

/// One pixel of Floyd–Steinberg error diffusion. `incoming` is the cell's error
/// from the row above and `carry` the 7/16 share from the previous pixel in
/// this row, both in sixteenths. Returns whether the pixel is white and its
/// error.
#[inline(always)]
fn quantize_fs(level: i32, incoming: i16, carry: i32) -> (bool, i32) {
    let value = level + ((i32::from(incoming) + carry + 8) >> 4);
    let white = value >= 128;
    (white, if white { value - 255 } else { value })
}

/// Serpentine Floyd–Steinberg left to right. Pixel `x` reads cell `x + 1` of
/// `above` and finishes cell `x` of `below`. The cells below the current pixel
/// and the next one are still collecting error, so they ride in registers
/// (`here` and `ahead`) and each cell is written exactly once, which also means
/// `below` needs no clearing first.
fn fs_rightward(luma: &[u8], above: &[i16], below: &mut [i16], out: &mut [u8], sharpen: bool) {
    let width = luma.len();
    let (Some(incoming), Some((finished, tail))) =
        (above.get(1..=width), below.split_at_mut_checked(width))
    else {
        return;
    };
    let mut outs = out.iter_mut();
    let (mut carry, mut here, mut ahead) = (0i32, 0i32, 0i32);
    let mut bits = 0u32;
    for (x, (&error, cell)) in incoming.iter().zip(finished.iter_mut()).enumerate() {
        let level = sample_level(luma, x, sharpen);
        let (white, e) = quantize_fs(level, error, carry);
        *cell = (here + 3 * e) as i16;
        here = ahead + 5 * e;
        ahead = e;
        carry = 7 * e;
        bits = (bits << 1) | u32::from(white);
        if x & 7 == 7 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let [below_last, past_edge, ..] = tail {
        *below_last = here as i16;
        *past_edge = ahead as i16;
    }
    let partial = width & 7;
    if partial != 0 {
        let pad = 8 - partial;
        if let Some(byte) = outs.next() {
            *byte = ((bits << pad) | ((1 << pad) - 1)) as u8;
        }
    }
}

/// Serpentine Floyd–Steinberg right to left: the mirror image of
/// [`fs_rightward`]. Pixel `x` finishes cell `x + 2` of `below`, and bytes fill
/// from the last one, which starts with its padding bits already white.
fn fs_leftward(luma: &[u8], above: &[i16], below: &mut [i16], out: &mut [u8], sharpen: bool) {
    let width = luma.len();
    let (Some(incoming), Some((head, finished))) =
        (above.get(1..=width), below.split_at_mut_checked(2))
    else {
        return;
    };
    let mut outs = out.iter_mut().rev();
    let (mut carry, mut here, mut ahead) = (0i32, 0i32, 0i32);
    let mut bits = match width & 7 {
        0 => 0,
        partial => 0xFFu32 >> partial,
    };
    for (x, (&error, cell)) in incoming.iter().zip(finished.iter_mut()).enumerate().rev() {
        let level = sample_level(luma, x, sharpen);
        let (white, e) = quantize_fs(level, error, carry);
        *cell = (here + 3 * e) as i16;
        here = ahead + 5 * e;
        ahead = e;
        carry = 7 * e;
        bits |= u32::from(white) << (7 - (x & 7));
        if x & 7 == 0 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let [past_edge, below_first] = head {
        *below_first = here as i16;
        *past_edge = ahead as i16;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn dither_with(
        width: u32,
        rows: &[Vec<u8>],
        fill: u8,
        mode: DitherMode,
        sharpen: bool,
    ) -> Vec<Vec<u8>> {
        let mut scratch = vec![fill; Ditherer::scratch_bytes(width)];
        let mut ditherer = Ditherer::with_mode(&mut scratch, width, mode)
            .unwrap()
            .with_sharpen(sharpen);
        rows.iter()
            .map(|row| {
                let mut out = vec![0x5A; Ditherer::packed_len(width)];
                ditherer.row(row, &mut out).unwrap();
                out
            })
            .collect()
    }

    fn dither(width: u32, rows: &[Vec<u8>], fill: u8) -> Vec<Vec<u8>> {
        let mut scratch = vec![fill; Ditherer::scratch_bytes(width)];
        let mut ditherer = Ditherer::new(&mut scratch, width).unwrap();
        rows.iter()
            .map(|row| {
                let mut out = vec![0x5A; Ditherer::packed_len(width)];
                ditherer.row(row, &mut out).unwrap();
                out
            })
            .collect()
    }

    /// Textbook serpentine Floyd–Steinberg with whole-image error arrays.
    fn reference_fs(width: usize, rows: &[Vec<u8>], sharpen: bool) -> Vec<Vec<u8>> {
        let mut errors = vec![vec![0i32; width + 2]; rows.len() + 1];
        let mut out = Vec::new();
        for (y, row) in rows.iter().enumerate() {
            let mut packed = vec![0xFFu8; width.div_ceil(8)];
            let order: Vec<usize> = if y % 2 == 0 {
                (0..width).collect()
            } else {
                (0..width).rev().collect()
            };
            let step: isize = if y % 2 == 0 { 1 } else { -1 };
            for x in order {
                let cell = x + 1;
                let value = sample_level(row, x, sharpen) + ((errors[y][cell] + 8) >> 4);
                let white = value >= 128;
                let e = value - if white { 255 } else { 0 };
                if !white {
                    packed[x / 8] &= !(0x80 >> (x % 8));
                }
                let ahead = (cell as isize + step) as usize;
                let behind = (cell as isize - step) as usize;
                errors[y][ahead] += 7 * e;
                errors[y + 1][behind] += 3 * e;
                errors[y + 1][cell] += 5 * e;
                errors[y + 1][ahead] += e;
            }
            out.push(packed);
        }
        out
    }

    /// Textbook serpentine Atkinson with whole-image error arrays.
    fn reference_atkinson(width: usize, rows: &[Vec<u8>], sharpen: bool) -> Vec<Vec<u8>> {
        let mut errors = vec![vec![0i32; width + 4]; rows.len() + 2];
        let mut out = Vec::new();
        for (y, row) in rows.iter().enumerate() {
            let mut packed = vec![0xFFu8; width.div_ceil(8)];
            let order: Vec<usize> = if y % 2 == 0 {
                (0..width).collect()
            } else {
                (0..width).rev().collect()
            };
            let step: isize = if y % 2 == 0 { 1 } else { -1 };
            for x in order {
                let cell = x + 2;
                let value = sample_level(row, x, sharpen) + ((errors[y][cell] + 4) >> 3);
                let white = value >= 128;
                let e = value - if white { 255 } else { 0 };
                if !white {
                    packed[x / 8] &= !(0x80 >> (x % 8));
                }
                let ahead1 = (cell as isize + step) as usize;
                let ahead2 = (cell as isize + 2 * step) as usize;
                let behind = (cell as isize - step) as usize;
                errors[y][ahead1] += e;
                errors[y][ahead2] += e;
                errors[y + 1][behind] += e;
                errors[y + 1][cell] += e;
                errors[y + 1][ahead1] += e;
                errors[y + 2][cell] += e;
            }
            out.push(packed);
        }
        out
    }

    #[test]
    fn white_stays_white_and_black_stays_black() {
        for mode in [DitherMode::Atkinson, DitherMode::FloydSteinberg] {
            for sharpen in [false, true] {
                for width in [1u32, 7, 8, 9, 16, 33, 800] {
                    let white = dither_with(
                        width,
                        &vec![vec![255; width as usize]; 5],
                        0xA5,
                        mode,
                        sharpen,
                    );
                    assert!(
                        white.iter().flatten().all(|&b| b == 0xFF),
                        "{mode:?} sharpen={sharpen} width {width}"
                    );

                    let black = dither_with(
                        width,
                        &vec![vec![0; width as usize]; 5],
                        0xA5,
                        mode,
                        sharpen,
                    );
                    let partial = width % 8;
                    for row in &black {
                        let (last, full) = row.split_last().unwrap();
                        assert!(
                            full.iter().all(|&b| b == 0),
                            "{mode:?} sharpen={sharpen} width {width}"
                        );
                        // Padding bits past the last pixel are white.
                        let expected = if partial == 0 { 0 } else { 0xFF >> partial };
                        assert_eq!(*last, expected, "width {width}");
                    }
                }
            }
        }
    }

    #[test]
    fn tone_curve_lifts_shadows_midtones_and_clips_white_point() {
        assert_eq!(tone_map(0), 0);
        assert_eq!(tone_map(WHITE_POINT), 255);
        assert_eq!(tone_map(255), 255);
        assert!(tone_map(WHITE_POINT - 1) < 255);
        // Monotonic, so no tone is ever darkened past a darker one.
        for luma in 1..=255u8 {
            assert!(tone_map(luma) >= tone_map(luma - 1), "{luma}");
        }
        // Perceptual dot-gain lift: shadows and midtones map strictly brighter
        // than linear 255/240 stretch, while highlights below WHITE_POINT stay
        // below Atkinson's white clip (224) so light gray bars remain visible.
        assert!(tone_map(40) > 48, "shadow lift: {}", tone_map(40));
        assert!(tone_map(128) > 136, "midtone lift: {}", tone_map(128));
        assert!(tone_map(200) < 216, "highlight detail: {}", tone_map(200));

        let width = 64u32;
        for gray in WHITE_POINT..=255 {
            let rows = dither(width, &vec![vec![gray; width as usize]; 8], 0xA5);
            assert!(rows.iter().flatten().all(|&b| b == 0xFF), "gray {gray}");
        }
    }

    #[test]
    fn tonal_ramp_separates_shadows_midtones_and_highlights() {
        let (width, height) = (64u32, 64usize);
        let white_pct = |gray: u8| -> u32 {
            let rows = dither(width, &vec![vec![gray; width as usize]; height], 0xA5);
            let white: u32 = rows.iter().flatten().map(|b| b.count_ones()).sum();
            white * 100 / (width * height as u32)
        };
        let p40 = white_pct(40);
        let p80 = white_pct(80);
        let p128 = white_pct(128);
        let p160 = white_pct(160);
        let p200 = white_pct(200);
        // Distinct, strictly increasing white coverage with dot-gain lift at
        // mid-gray (~55% white) and visible highlight stipple at 200 (~90%).
        assert!((10..=22).contains(&p40), "p40={p40}%");
        assert!((28..=42).contains(&p80), "p80={p80}%");
        assert!((50..=62).contains(&p128), "p128={p128}%");
        assert!((64..=78).contains(&p160), "p160={p160}%");
        assert!((84..=95).contains(&p200), "p200={p200}%");
    }

    #[test]
    fn packs_msb_first_with_white_padding() {
        // Pure black and white carry no error and are invariant under
        // sharpening, so the bits are exact in both modes.
        let row = vec![255, 0, 255, 0, 0, 0, 0, 0, 0, 255];
        for mode in [DitherMode::Atkinson, DitherMode::FloydSteinberg] {
            let out = dither_with(10, &[row.clone(), row.clone()], 0, mode, true);
            assert_eq!(out[0], vec![0b1010_0000, 0b0111_1111]);
            // The second row runs right to left and must pack identically.
            assert_eq!(out[1], vec![0b1010_0000, 0b0111_1111]);

            assert_eq!(
                dither_with(3, &[vec![0, 255, 0]], 0, mode, true),
                vec![vec![0b0101_1111]]
            );
            assert_eq!(
                dither_with(1, &[vec![0]], 0, mode, true),
                vec![vec![0b0111_1111]]
            );
            assert_eq!(
                dither_with(8, &[vec![0, 0, 0, 0, 0, 0, 0, 255]], 0, mode, true),
                vec![vec![0b0000_0001]]
            );
        }
    }

    #[test]
    fn matches_the_textbook_algorithms_and_ignores_dirty_scratch() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for width in [1usize, 2, 3, 7, 8, 9, 31, 33, 100] {
            let rows: Vec<Vec<u8>> = (0..11)
                .map(|_| (0..width).map(|_| next() as u8).collect())
                .collect();
            for sharpen in [false, true] {
                let want_atk = reference_atkinson(width, &rows, sharpen);
                let want_fs = reference_fs(width, &rows, sharpen);
                for fill in [0u8, 0xA5, 0xFF] {
                    assert_eq!(
                        dither_with(width as u32, &rows, fill, DitherMode::Atkinson, sharpen),
                        want_atk,
                        "atkinson sharpen={sharpen} width {width} fill {fill:#x}"
                    );
                    assert_eq!(
                        dither_with(
                            width as u32,
                            &rows,
                            fill,
                            DitherMode::FloydSteinberg,
                            sharpen
                        ),
                        want_fs,
                        "fs sharpen={sharpen} width {width} fill {fill:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn sharpening_preserves_fine_engraving_lines_without_paper_speckle() {
        // Off-white paper (240..255) mixed with 1-px mid-gray hatching (155):
        // paper stays pure white while hatching registers black dots.
        let width = 64u32;
        let rows: Vec<Vec<u8>> = (0..16)
            .map(|y| {
                (0..width as usize)
                    .map(|x| {
                        if (x + y) % 8 == 0 {
                            155
                        } else {
                            240 + ((x * 3 + y) % 16) as u8
                        }
                    })
                    .collect()
            })
            .collect();
        let sharp = dither_with(width, &rows, 0xA5, DitherMode::Atkinson, true);
        let unsharp = dither_with(width, &rows, 0xA5, DitherMode::Atkinson, false);
        let black_count = |img: &[Vec<u8>]| -> u32 {
            let total = width * img.len() as u32;
            let white: u32 = img.iter().flatten().map(|b| b.count_ones()).sum();
            total - white
        };
        assert!(
            black_count(&sharp) > black_count(&unsharp),
            "sharpened hatching should retain more ink ({} vs {})",
            black_count(&sharp),
            black_count(&unsharp)
        );
        // Pure off-white paper (240..255) has zero speckle even with sharpening.
        let paper: Vec<Vec<u8>> = (0..8)
            .map(|y| {
                (0..width as usize)
                    .map(|x| 240 + ((x * 7 + y * 11) % 16) as u8)
                    .collect()
            })
            .collect();
        let out = dither_with(width, &paper, 0xA5, DitherMode::Atkinson, true);
        assert!(out.iter().flatten().all(|&b| b == 0xFF));
    }

    #[test]
    fn is_deterministic() {
        let rows: Vec<Vec<u8>> = (0..20)
            .map(|y| (0..50).map(|x| ((x * 5 + y * 3) % 256) as u8).collect())
            .collect();
        assert_eq!(dither(50, &rows, 0xA5), dither(50, &rows, 0x00));
    }

    #[test]
    fn works_on_misaligned_scratch() {
        let rows: Vec<Vec<u8>> = (0..4).map(|y| vec![60 + y * 20; 21]).collect();
        let expected = dither(21, &rows, 0);
        let mut backing = vec![0xA5u8; Ditherer::scratch_bytes(21) + 1];
        for offset in 0..2 {
            let scratch = &mut backing[offset..offset + Ditherer::scratch_bytes(21)];
            let mut ditherer = Ditherer::new(scratch, 21).unwrap();
            for (row, want) in rows.iter().zip(&expected) {
                let mut out = [0u8; 3];
                ditherer.row(row, &mut out).unwrap();
                assert_eq!(&out[..], &want[..]);
            }
        }
    }

    #[test]
    fn rejects_bad_arguments() {
        let mut scratch = vec![0u8; Ditherer::scratch_bytes(10)];
        assert_eq!(
            Ditherer::new(&mut scratch, 0).err(),
            Some(DitherError::BadWidth)
        );
        assert_eq!(
            Ditherer::new(&mut scratch[1..], 10).err(),
            Some(DitherError::ScratchTooSmall)
        );
        let mut ditherer = Ditherer::new(&mut scratch, 10).unwrap();
        let mut out = [0u8; 2];
        assert_eq!(ditherer.row(&[0; 9], &mut out), Err(DitherError::BadRow));
        assert_eq!(
            ditherer.row(&[0; 10], &mut out[..1]),
            Err(DitherError::BadRow)
        );
        assert_eq!(ditherer.row(&[0; 10], &mut out), Ok(()));
    }
}
