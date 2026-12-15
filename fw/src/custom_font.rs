// The submodule paths are spelled out so a host test can include this file
// by `#[path]` (`ui/tests/custom_font_styles.rs`): a file loaded that way
// looks for its submodules beside itself, not in `custom_font/`.
#[cfg(feature = "bench-serial")]
#[path = "custom_font/bench.rs"]
pub(crate) mod bench;

use crate::reader_store::ReaderStore;
use display::fb::{Framebuffer, GlyphPainter};
use display::font::{
    fixed_ceil, fixed_round, kerning_index, FontSize, FontStyle, FontWeight, GlyphMetric,
    KERN_ROWS, STYLE_MARKER,
};
use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use proto::cache::PageRecord;
use proto::font_pack::{
    font_pack_codepoint_index, FontPackFaceRecord, FontPackKerningRecord, FONT_PACK_DIR,
    FONT_PACK_FACE_BOLD, FONT_PACK_FACE_BOLD_ITALIC, FONT_PACK_FACE_ITALIC, FONT_PACK_FACE_REGULAR,
    FONT_PACK_FILE, FONT_PACK_KERNING_BYTES, FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_LARGE,
    FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL,
};
use proto::image::token::{inline_pieces, InlinePiece};
use proto::text::TextAlign;

// Both submodules are named by path, so that host tests (and rustfmt)
// find them from a test that includes this file.
#[path = "custom_font/bitmap_cache.rs"]
mod bitmap_cache;
pub(crate) use bitmap_cache::BitmapCache;

const MAX_ROW_BYTES: usize = 32;
const MAX_GLYPH_BYTES: usize = 512;

/// Printable ASCII is the first codepoint range of the pack
/// (`font_pack_codepoint_index(0x20) == 0`), so a face's ASCII metrics are
/// one contiguous run at the start of its metric table.
const ASCII_METRIC_COUNT: usize = 95;
const ASCII_FIRST: u16 = 0x20;
const ASCII_LAST: u16 = 0x7E;
/// Regular/Italic/Bold/BoldItalic of the active size all stay resident.
const METRIC_CACHE_SLOTS: usize = 4;
/// Non-ASCII glyphs (typographic punctuation plus accented European letters)
/// kept resident across turns with Clock eviction.
const NON_ASCII_METRIC_SLOTS: usize = 24;
/// Maximum kerning pairs cached per custom face (matches `MAX_KERNING_ENTRIES`
/// in `tools/fontgen_common.py`).
const MAX_KERN_PAIRS: usize = 1024;
/// X4 keeps both Regular and Italic kerning tables resident; X3 keeps one
/// resident slot to preserve >40 KB main-stack headroom.
const KERN_CACHE_SLOTS: usize = if cfg!(feature = "device-x3") { 1 } else { 2 };

/// Outcome of drawing a custom-font reading page body with cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrawOutcome {
    /// Every block on the page drew cleanly in the custom face.
    Complete,
    /// `go_on` asked to stop early (a button press arrived while staging).
    Aborted,
    /// The custom pack could not open or failed to draw a line.
    Failed,
}

/// Distinct cache key per `(pack identity, size, weight)` so switching font
/// pack, type size, or weight clears the persistent bitmap cache cleanly while
/// letting Regular/Italic/Bold/BoldItalic of the active size coexist.
pub(crate) fn bitmap_cache_key(identity: u64, size: FontSize, weight: FontWeight) -> u64 {
    let variant = ((size as u64) & 0xF) | (((weight as u64) & 0xF) << 4);
    identity ^ variant.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17)
}

/// RAM cache of printable-ASCII metrics, hot non-ASCII metrics, and resident
/// kerning tables for custom font faces.
///
/// Line measurement during a cold book build calls into the pack once per
/// character of the whole book; without this cache each call was a
/// directory walk, a file open, a seek, and a 12-byte read. Slots are keyed by
/// pack identity plus table offset, so a changed pack or size misses and
/// refills naturally.
pub(crate) struct MetricCache {
    slots: [MetricSlot; METRIC_CACHE_SLOTS],
    next_evict: usize,
    non_ascii: [NonAsciiMetricSlot; NON_ASCII_METRIC_SLOTS],
    non_ascii_hand: usize,
    kerning: [KerningSlot; KERN_CACHE_SLOTS],
    kerning_hand: usize,
}

#[derive(Clone, Copy)]
struct MetricSlot {
    key: Option<(u64, u32)>,
    records: [[u8; FONT_PACK_METRIC_BYTES]; ASCII_METRIC_COUNT],
}

const EMPTY_METRIC_SLOT: MetricSlot = MetricSlot {
    key: None,
    records: [[0u8; FONT_PACK_METRIC_BYTES]; ASCII_METRIC_COUNT],
};

/// A glyph record from a custom pack: where its bits sit in the face's
/// bitmap block, then its placement and advance. Built-in faces keep these
/// in `display::font`; a pack keeps its own fixed 12-byte records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackGlyph {
    offset: u32,
    len: u16,
    advance_fp: u16,
    width: u8,
    height: u8,
    x_offset: i8,
    y_offset: i8,
}

impl PackGlyph {
    fn metric(&self) -> GlyphMetric {
        GlyphMetric {
            width: self.width,
            height: self.height,
            x_offset: self.x_offset,
            y_offset: self.y_offset,
            advance_fp: self.advance_fp,
        }
    }
}

#[derive(Clone, Copy)]
struct NonAsciiMetricSlot {
    identity: u64,
    metrics_offset: u32,
    codepoint: u16,
    valid: bool,
    used: bool,
    metric: PackGlyph,
}

const EMPTY_PACK_GLYPH: PackGlyph = PackGlyph {
    offset: 0,
    len: 0,
    advance_fp: 0,
    width: 0,
    height: 0,
    x_offset: 0,
    y_offset: 0,
};

const EMPTY_NON_ASCII_SLOT: NonAsciiMetricSlot = NonAsciiMetricSlot {
    identity: 0,
    metrics_offset: 0,
    codepoint: 0,
    valid: false,
    used: false,
    metric: EMPTY_PACK_GLYPH,
};

#[derive(Clone, Copy)]
struct KerningSlot {
    key: Option<(u64, u32)>,
    rows: [u16; KERN_ROWS],
    pairs: [u16; MAX_KERN_PAIRS],
    used: bool,
}

const EMPTY_KERNING_SLOT: KerningSlot = KerningSlot {
    key: None,
    rows: [0; KERN_ROWS],
    pairs: [0; MAX_KERN_PAIRS],
    used: false,
};

impl KerningSlot {
    fn lookup_pair(&self, left: u16, right: u16) -> i16 {
        let (Some(left), Some(right)) = (kerning_index(left), kerning_index(right)) else {
            return 0;
        };
        let start = self.rows[left] as usize;
        let end = self.rows[left + 1] as usize;
        let Some(slice) = self.pairs.get(start..end) else {
            return 0;
        };
        let right = right as u16;
        match slice.binary_search_by(|pair| (pair >> 9).cmp(&right)) {
            Ok(index) => ((slice[index] << 7) as i16) >> 7,
            Err(_) => 0,
        }
    }
}

impl MetricCache {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [EMPTY_METRIC_SLOT; METRIC_CACHE_SLOTS],
            next_evict: 0,
            non_ascii: [EMPTY_NON_ASCII_SLOT; NON_ASCII_METRIC_SLOTS],
            non_ascii_hand: 0,
            kerning: [EMPTY_KERNING_SLOT; KERN_CACHE_SLOTS],
            kerning_hand: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.key = None;
        }
        for slot in &mut self.non_ascii {
            slot.valid = false;
            slot.used = false;
        }
        for slot in &mut self.kerning {
            slot.key = None;
            slot.used = false;
        }
        self.next_evict = 0;
        self.non_ascii_hand = 0;
        self.kerning_hand = 0;
    }

    fn resolved_codepoint(face: FontPackFaceRecord, ch: char) -> u16 {
        let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
        let has = |cp: u16| {
            font_pack_codepoint_index(cp).is_some_and(|index| index < face.metric_count as usize)
        };
        if has(codepoint) {
            codepoint
        } else if let Some(digit) =
            display::font::superscript_fallback_digit(codepoint).filter(|&d| has(d))
        {
            digit
        } else {
            b'?' as u16
        }
    }

    /// Serve a cached metric without touching the card. `None` means the
    /// caller must open the pack.
    fn lookup(
        &mut self,
        identity: u64,
        face: FontPackFaceRecord,
        ch: char,
    ) -> Option<(u16, PackGlyph)> {
        let drawn = Self::resolved_codepoint(face, ch);
        if (ASCII_FIRST..=ASCII_LAST).contains(&drawn) {
            let index = usize::from(drawn - ASCII_FIRST);
            let key = (identity, face.metrics_offset);
            return self
                .slots
                .iter()
                .find(|slot| slot.key == Some(key))
                .map(|slot| (drawn, decode_metric(&slot.records[index])));
        }
        for slot in &mut self.non_ascii {
            if slot.valid
                && slot.identity == identity
                && slot.metrics_offset == face.metrics_offset
                && slot.codepoint == drawn
            {
                slot.used = true;
                return Some((drawn, slot.metric));
            }
        }
        None
    }

    /// Fill the face's slot from an open pack file (one sequential sweep of
    /// its ASCII run), then serve the char. Non-ASCII and packs without the
    /// full ASCII range fall back to the per-char read.
    fn fill_and_lookup<
        D,
        T,
        const MAX_DIRS: usize,
        const MAX_FILES: usize,
        const MAX_VOLUMES: usize,
    >(
        &mut self,
        file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
        identity: u64,
        face: FontPackFaceRecord,
        ch: char,
    ) -> Option<(u16, PackGlyph)>
    where
        D: embedded_sdmmc::BlockDevice,
        T: TimeSource,
    {
        if let Some(found) = self.lookup(identity, face, ch) {
            return Some(found);
        }
        let drawn = Self::resolved_codepoint(face, ch);
        if !(ASCII_FIRST..=ASCII_LAST).contains(&drawn) {
            let metric = metric(file, face, drawn)?;
            let slot_index = self.alloc_non_ascii_slot();
            self.non_ascii[slot_index] = NonAsciiMetricSlot {
                identity,
                metrics_offset: face.metrics_offset,
                codepoint: drawn,
                valid: true,
                used: true,
                metric,
            };
            return Some((drawn, metric));
        }
        let index = usize::from(drawn - ASCII_FIRST);
        if (face.metric_count as usize) < ASCII_METRIC_COUNT {
            return metric(file, face, drawn).map(|glyph| (drawn, glyph));
        }
        let key = (identity, face.metrics_offset);
        let slot_index = self
            .slots
            .iter()
            .position(|slot| slot.key.is_none())
            .unwrap_or_else(|| {
                let evict = self.next_evict;
                self.next_evict = (self.next_evict + 1) % METRIC_CACHE_SLOTS;
                evict
            });
        let slot = &mut self.slots[slot_index];
        slot.key = None;
        file.seek_from_start(face.metrics_offset).ok()?;
        for record in slot.records.iter_mut() {
            read_full(file, record)?;
        }
        slot.key = Some(key);
        Some((drawn, decode_metric(&slot.records[index])))
    }

    fn alloc_non_ascii_slot(&mut self) -> usize {
        if let Some(empty) = self.non_ascii.iter().position(|slot| !slot.valid) {
            return empty;
        }
        loop {
            let index = self.non_ascii_hand;
            self.non_ascii_hand = (self.non_ascii_hand + 1) % NON_ASCII_METRIC_SLOTS;
            if !self.non_ascii[index].used {
                return index;
            }
            self.non_ascii[index].used = false;
        }
    }

    /// Look up kerning from RAM without touching SD. Returns `None` only when
    /// the face has kerning pairs that are not yet loaded.
    fn lookup_kerning(
        &mut self,
        identity: u64,
        face: FontPackFaceRecord,
        left: u16,
        right: u16,
    ) -> Option<i16> {
        if face.kerning_count == 0
            || kerning_index(left).is_none()
            || kerning_index(right).is_none()
        {
            return Some(0);
        }
        let key = (identity, face.kerning_offset);
        for slot in &mut self.kerning {
            if slot.key == Some(key) {
                slot.used = true;
                return Some(slot.lookup_pair(left, right));
            }
        }
        None
    }

    fn kerning_resident(&self, identity: u64, face: FontPackFaceRecord) -> bool {
        face.kerning_count == 0
            || self
                .kerning
                .iter()
                .any(|slot| slot.key == Some((identity, face.kerning_offset)))
    }

    fn fill_and_lookup_kerning<
        D,
        T,
        const MAX_DIRS: usize,
        const MAX_FILES: usize,
        const MAX_VOLUMES: usize,
    >(
        &mut self,
        file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
        identity: u64,
        face: FontPackFaceRecord,
        left: u16,
        right: u16,
    ) -> i16
    where
        D: embedded_sdmmc::BlockDevice,
        T: TimeSource,
    {
        if let Some(adjust) = self.lookup_kerning(identity, face, left, right) {
            return adjust;
        }
        let slot_index = self.alloc_kerning_slot();
        let slot = &mut self.kerning[slot_index];
        slot.key = None;
        slot.used = false;
        slot.rows = [0; KERN_ROWS];
        if file.seek_from_start(face.kerning_offset).is_err() {
            return 0;
        }
        const BATCH: usize = 32;
        let mut chunk = [0u8; FONT_PACK_KERNING_BYTES * BATCH];
        let mut remaining = face.kerning_count as usize;
        let mut pair_count = 0usize;
        let mut current_left = 0usize;
        while remaining > 0 {
            let count = remaining.min(BATCH);
            let byte_len = count * FONT_PACK_KERNING_BYTES;
            if read_full(file, &mut chunk[..byte_len]).is_none() {
                return 0;
            }
            remaining -= count;
            for record in chunk[..byte_len].chunks_exact(FONT_PACK_KERNING_BYTES) {
                let Ok(kern) = FontPackKerningRecord::decode(record) else {
                    continue;
                };
                let (Some(left_idx), Some(right_idx)) =
                    (kerning_index(kern.left), kerning_index(kern.right))
                else {
                    continue;
                };
                if left_idx < current_left || pair_count >= MAX_KERN_PAIRS {
                    continue;
                }
                while current_left < left_idx {
                    current_left += 1;
                    slot.rows[current_left] = pair_count as u16;
                }
                let clamped = kern.adjust_fp.clamp(-256, 255);
                let packed = ((right_idx as u16) << 9) | ((clamped as u16) & 0x01FF);
                let row_start = slot.rows[current_left] as usize;
                let mut pos = pair_count;
                while pos > row_start && (slot.pairs[pos - 1] >> 9) > (right_idx as u16) {
                    slot.pairs[pos] = slot.pairs[pos - 1];
                    pos -= 1;
                }
                slot.pairs[pos] = packed;
                pair_count += 1;
            }
        }
        while current_left + 1 < KERN_ROWS {
            current_left += 1;
            slot.rows[current_left] = pair_count as u16;
        }
        slot.key = Some((identity, face.kerning_offset));
        slot.used = true;
        slot.lookup_pair(left, right)
    }

    fn alloc_kerning_slot(&mut self) -> usize {
        if let Some(empty) = self.kerning.iter().position(|slot| slot.key.is_none()) {
            return empty;
        }
        loop {
            let index = self.kerning_hand;
            let next = index + 1;
            self.kerning_hand = if next >= KERN_CACHE_SLOTS { 0 } else { next };
            if !self.kerning[index].used {
                return index;
            }
            self.kerning[index].used = false;
        }
    }
}

/// Draws one page of reading-body blocks in the custom face, as
/// `ui::reading::draw_reading_page_body` does in a built-in one: image
/// blocks go to `draw_image` with their placement, and their text (an
/// image token) is never drawn; so do the images inside a line, where they
/// stand among its text. False when the face cannot draw a line, which
/// leaves the page part-drawn for the caller to redo.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_reading_page_body<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    fb: &mut Framebuffer,
    source: &ReaderStore,
    cache: &mut MetricCache,
    bitmaps: &mut BitmapCache,
    page: PageRecord,
    draw_image: impl FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    draw_reading_page_body_while(root, fb, source, cache, bitmaps, page, draw_image, || true)
        == DrawOutcome::Complete
}

/// [`draw_reading_page_body`] that asks `go_on` before each line/block and
/// stops early with [`DrawOutcome::Aborted`] when it says no (for staging the
/// next page while yielding cleanly to button presses).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_reading_page_body_while<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    fb: &mut Framebuffer,
    source: &ReaderStore,
    cache: &mut MetricCache,
    bitmaps: &mut BitmapCache,
    page: PageRecord,
    mut draw_image: impl FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    mut go_on: impl FnMut() -> bool,
) -> DrawOutcome
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !source.custom_font_available() {
        return DrawOutcome::Failed;
    }
    if !go_on() {
        return DrawOutcome::Aborted;
    }
    let Some(xteink) = root.open_dir(proto::cache::CACHE_ROOT_DIR).ok() else {
        return DrawOutcome::Failed;
    };
    let Some(fonts) = xteink.open_dir(FONT_PACK_DIR).ok() else {
        return DrawOutcome::Failed;
    };
    let open_name = source.custom_font_open_name().unwrap_or(FONT_PACK_FILE);
    let Some(file) = fonts.open_file_in_dir(open_name, Mode::ReadOnly).ok() else {
        return DrawOutcome::Failed;
    };
    let settings = source.type_settings();
    let bitmap_key = bitmap_cache_key(
        source.custom_font_identity(),
        settings.size,
        settings.weight,
    );
    let mut font = CustomFontFile {
        file: &file,
        source,
        cache,
        bitmaps,
        bitmap_key,
    };
    let page_box = ui::reading::ReadingBlocks::page_box(source);
    let mut outcome = DrawOutcome::Complete;
    ui::reading::for_each_drawable_block(source, page, |block| {
        if !go_on() {
            outcome = DrawOutcome::Aborted;
            return false;
        }
        if let Some(image) = block.image {
            draw_image(fb, &image);
            return true;
        }
        if block.record.has_inline_images() {
            let images = ui::reading::InlineImages::for_line(source, block.record);
            if font
                .draw_inline_line(fb, &images, &block, page_box, &mut draw_image)
                .is_none()
            {
                outcome = DrawOutcome::Failed;
                return false;
            }
            return true;
        }
        if block.record.line_count != 1 {
            outcome = DrawOutcome::Failed;
            return false;
        }
        let x = match block.record.align {
            TextAlign::Center => {
                let width = font
                    .styled_ink_width(block.text, settings.size, settings.weight, block.style)
                    .min(page_box.right - page_box.left);
                ((page_box.left + page_box.right - width) / 2).max(page_box.left)
            }
            TextAlign::Right => {
                let width = font
                    .styled_ink_width(block.text, settings.size, settings.weight, block.style)
                    .min(page_box.right - page_box.left);
                (page_box.right - width).max(page_box.left)
            }
            TextAlign::Left | TextAlign::Justify => {
                page_box.x_for(block.record.role) + block.indent
            }
        };
        let drawn = if block.record.align == TextAlign::Justify && !block.paragraph_end {
            font.draw_justified_line(
                fb,
                block.text,
                settings.size,
                settings.weight,
                block.style,
                x,
                block.y,
                page_box.right,
            )
        } else {
            font.draw_styled_line(
                fb,
                block.text,
                settings.size,
                settings.weight,
                block.style,
                x,
                block.y,
            )
        };
        if drawn.is_none() {
            outcome = DrawOutcome::Failed;
            return false;
        }
        true
    });
    outcome
}

/// Measure a whole styled text run while keeping one font-pack handle open
/// (or skipping SD entirely when every glyph metric and kerning table is
/// already resident in `cache`). Feeds `(style, drawn_codepoint, kern_fp,
/// metric)` into `visit`, updating `previous` across runs and resetting it on
/// style markers so layout measurement and drawing stay 100% bit-exact.
#[allow(clippy::too_many_arguments)]
pub(crate) fn for_each_metric<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source: &ReaderStore,
    cache: &mut MetricCache,
    size: FontSize,
    weight: FontWeight,
    default_style: FontStyle,
    previous: &mut Option<u16>,
    text: &str,
    mut visit: impl FnMut(FontStyle, u16, i16, Option<GlyphMetric>),
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let identity = source.custom_font_identity();
    // Fast RAM path: avoid FAT walks and file opens when all metrics and
    // kerning tables needed for this run are already cached.
    if text_is_cached(source, cache, identity, size, weight, default_style, text) {
        let mut style = default_style;
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    *previous = None;
                    style = display::font::style_from_marker_code(code).unwrap_or(style);
                }
                continue;
            }
            let Some(face) = custom_face(source, size, weight, style) else {
                *previous = Some(b'?' as u16);
                visit(style, b'?' as u16, 0, None);
                continue;
            };
            let Some((drawn, glyph)) = cache.lookup(identity, face, ch) else {
                *previous = Some(b'?' as u16);
                visit(style, b'?' as u16, 0, None);
                continue;
            };
            let kern = previous
                .and_then(|left| cache.lookup_kerning(identity, face, left, drawn))
                .unwrap_or(0);
            *previous = Some(drawn);
            visit(style, drawn, kern, Some(glyph.metric()));
        }
        return;
    }

    let Ok(xteink) = root.open_dir(proto::cache::CACHE_ROOT_DIR) else {
        visit_missing_metrics(text, default_style, previous, &mut visit);
        return;
    };
    let Ok(fonts) = xteink.open_dir(FONT_PACK_DIR) else {
        visit_missing_metrics(text, default_style, previous, &mut visit);
        return;
    };
    let open_name = source.custom_font_open_name().unwrap_or(FONT_PACK_FILE);
    let Ok(file) = fonts.open_file_in_dir(open_name, Mode::ReadOnly) else {
        visit_missing_metrics(text, default_style, previous, &mut visit);
        return;
    };
    let mut style = default_style;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            if let Some(code) = chars.next() {
                *previous = None;
                style = display::font::style_from_marker_code(code).unwrap_or(style);
            }
            continue;
        }
        let Some(face) = custom_face(source, size, weight, style) else {
            *previous = Some(b'?' as u16);
            visit(style, b'?' as u16, 0, None);
            continue;
        };
        let Some((drawn, glyph)) = cache.fill_and_lookup(&file, identity, face, ch) else {
            *previous = Some(b'?' as u16);
            visit(style, b'?' as u16, 0, None);
            continue;
        };
        let kern = previous
            .map(|left| cache.fill_and_lookup_kerning(&file, identity, face, left, drawn))
            .unwrap_or(0);
        *previous = Some(drawn);
        visit(style, drawn, kern, Some(glyph.metric()));
    }
}

/// Look up the kerning adjustment between `left` and `right` in a custom face,
/// serving from RAM when cached and opening the pack only on a cache miss.
#[allow(clippy::too_many_arguments)]
pub(crate) fn kerning_adjust_fp<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source: &ReaderStore,
    cache: &mut MetricCache,
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
    left: u16,
    right: u16,
) -> i16
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(face) = custom_face(source, size, weight, style) else {
        return 0;
    };
    let identity = source.custom_font_identity();
    if let Some(adjust) = cache.lookup_kerning(identity, face, left, right) {
        return adjust;
    }
    let Ok(xteink) = root.open_dir(proto::cache::CACHE_ROOT_DIR) else {
        return 0;
    };
    let Ok(fonts) = xteink.open_dir(FONT_PACK_DIR) else {
        return 0;
    };
    let open_name = source.custom_font_open_name().unwrap_or(FONT_PACK_FILE);
    let Ok(file) = fonts.open_file_in_dir(open_name, Mode::ReadOnly) else {
        return 0;
    };
    cache.fill_and_lookup_kerning(&file, identity, face, left, right)
}

fn text_is_cached(
    source: &ReaderStore,
    cache: &MetricCache,
    identity: u64,
    size: FontSize,
    weight: FontWeight,
    default_style: FontStyle,
    text: &str,
) -> bool {
    let mut style = default_style;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            if let Some(code) = chars.next() {
                style = display::font::style_from_marker_code(code).unwrap_or(style);
            }
            continue;
        }
        let Some(face) = custom_face(source, size, weight, style) else {
            continue;
        };
        if !cache.kerning_resident(identity, face) {
            return false;
        }
        let drawn = MetricCache::resolved_codepoint(face, ch);
        if (ASCII_FIRST..=ASCII_LAST).contains(&drawn) {
            let key = (identity, face.metrics_offset);
            if !cache.slots.iter().any(|slot| slot.key == Some(key)) {
                return false;
            }
        } else if !cache.non_ascii.iter().any(|slot| {
            slot.valid
                && slot.identity == identity
                && slot.metrics_offset == face.metrics_offset
                && slot.codepoint == drawn
        }) {
            return false;
        }
    }
    true
}

fn visit_missing_metrics(
    text: &str,
    default_style: FontStyle,
    previous: &mut Option<u16>,
    visit: &mut impl FnMut(FontStyle, u16, i16, Option<GlyphMetric>),
) {
    let mut style = default_style;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            if let Some(code) = chars.next() {
                *previous = None;
                style = display::font::style_from_marker_code(code).unwrap_or(style);
            }
        } else {
            *previous = Some(b'?' as u16);
            visit(style, b'?' as u16, 0, None);
        }
    }
}

struct CustomFontFile<
    'file,
    'volume,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    file: &'file File<'volume, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source: &'file ReaderStore,
    cache: &'file mut MetricCache,
    bitmaps: &'file mut BitmapCache,
    bitmap_key: u64,
}

impl<
        'file,
        'volume,
        D,
        T,
        const MAX_DIRS: usize,
        const MAX_FILES: usize,
        const MAX_VOLUMES: usize,
    > CustomFontFile<'file, 'volume, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    #[allow(clippy::too_many_arguments)]
    fn draw_styled_line(
        &mut self,
        fb: &mut Framebuffer,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
        x: i16,
        baseline_y: i16,
    ) -> Option<i16> {
        let mut cursor_x = x;
        let mut run_start = 0usize;
        let mut style = default_style;
        let mut iter = text.char_indices().peekable();
        while let Some((index, ch)) = iter.next() {
            if ch != STYLE_MARKER {
                continue;
            }
            if run_start < index {
                cursor_x = self.draw_text(
                    fb,
                    &text[run_start..index],
                    size,
                    weight,
                    style,
                    cursor_x,
                    baseline_y,
                )?;
            }
            if let Some((code_index, code)) = iter.next() {
                style = display::font::style_from_marker_code(code).unwrap_or(style);
                run_start = code_index + code.len_utf8();
            } else {
                run_start = index + ch.len_utf8();
            }
        }
        if run_start < text.len() {
            cursor_x = self.draw_text(
                fb,
                &text[run_start..],
                size,
                weight,
                style,
                cursor_x,
                baseline_y,
            )?;
        }
        Some(cursor_x)
    }

    /// Justified counterpart of `draw_styled_line`, spreading the leftover
    /// width over inter-word spaces exactly as `ui::reading` does for the
    /// built-in faces.
    #[allow(clippy::too_many_arguments)]
    fn draw_justified_line(
        &mut self,
        fb: &mut Framebuffer,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
        x: i16,
        baseline_y: i16,
        right: i16,
    ) -> Option<i16> {
        let gaps = ui::reading::justify_gap_count(text);
        let natural = self.styled_ink_width(text, size, weight, default_style);
        let space = self
            .styled_ink_width(" x", size, weight, default_style)
            .saturating_sub(self.styled_ink_width("x", size, weight, default_style));
        let overhang = self.hanging_overhang(text, size, weight, default_style);
        let Some(extra) = ui::reading::justify_extra(x, natural, right + overhang, gaps, space)
        else {
            return self.draw_styled_line(fb, text, size, weight, default_style, x, baseline_y);
        };
        let mut gap_index = 0usize;
        let mut cursor_x = x;
        let completed = ui::reading::walk_styled_words(text, default_style, |step| {
            let next = match step {
                ui::reading::StyledWordStep::Word(word, style) => {
                    self.draw_styled_line(fb, word, size, weight, style, cursor_x, baseline_y)
                }
                ui::reading::StyledWordStep::Gap(style) => self
                    .draw_text(fb, " ", size, weight, style, cursor_x, baseline_y)
                    .map(|after_space| {
                        let step_x =
                            after_space + ui::reading::justified_gap_extra(extra, gaps, gap_index);
                        gap_index += 1;
                        step_x
                    }),
            };
            match next {
                Some(next_x) => {
                    cursor_x = next_x;
                    true
                }
                None => false,
            }
        });
        completed.then_some(cursor_x)
    }

    /// A line holding inline images, aligned as its record says: as the
    /// built-in draw does, in this face.
    fn draw_inline_line(
        &mut self,
        fb: &mut Framebuffer,
        images: &ui::reading::InlineImages,
        block: &ui::reading::ReaderDrawableBlock<'_>,
        page_box: ui::reading::PageBox,
        draw_image: &mut dyn FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    ) -> Option<i16> {
        let settings = self.source.type_settings();
        let (size, weight) = (settings.size, settings.weight);
        let line = InlineLine {
            images,
            size,
            weight,
            baseline_y: block.y,
        };
        match ui::reading::effective_align(block.record.align, settings) {
            TextAlign::Center => {
                let width = self
                    .inline_ink_width(block.text, size, weight, block.style)
                    .min(page_box.right - page_box.left);
                let x = ((page_box.left + page_box.right - width) / 2).max(page_box.left);
                self.draw_inline_styled_line(fb, &line, block.text, block.style, x, draw_image)
            }
            TextAlign::Right => {
                let width = self
                    .inline_ink_width(block.text, size, weight, block.style)
                    .min(page_box.right - page_box.left);
                let x = (page_box.right - width).max(page_box.left);
                self.draw_inline_styled_line(fb, &line, block.text, block.style, x, draw_image)
            }
            align => {
                let x = page_box.x_for(block.record.role) + block.indent;
                if align == TextAlign::Justify && !block.paragraph_end {
                    self.draw_justified_inline_line(
                        fb,
                        &line,
                        block.text,
                        block.style,
                        x,
                        page_box.right,
                        draw_image,
                    )
                } else {
                    self.draw_inline_styled_line(fb, &line, block.text, block.style, x, draw_image)
                }
            }
        }
    }

    /// `draw_styled_line` for a line holding inline images: the style
    /// carries on past each image, and each image goes to `draw_image`
    /// where it stands, its bottom row just above the baseline.
    fn draw_inline_styled_line(
        &mut self,
        fb: &mut Framebuffer,
        line: &InlineLine<'_>,
        text: &str,
        default_style: FontStyle,
        x: i16,
        draw_image: &mut dyn FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    ) -> Option<i16> {
        let mut cursor_x = x;
        let mut style = default_style;
        for piece in inline_pieces(text) {
            let run = match piece {
                InlinePiece::Image(token) => {
                    let image = line.images.place(token, cursor_x, line.baseline_y);
                    draw_image(fb, &image);
                    cursor_x = cursor_x.saturating_add(image.width as i16);
                    continue;
                }
                InlinePiece::Text(run) => run,
            };
            let mut run_start = 0usize;
            let mut iter = run.char_indices();
            while let Some((index, ch)) = iter.next() {
                if ch != STYLE_MARKER {
                    continue;
                }
                if run_start < index {
                    cursor_x = self.draw_text(
                        fb,
                        &run[run_start..index],
                        line.size,
                        line.weight,
                        style,
                        cursor_x,
                        line.baseline_y,
                    )?;
                }
                if let Some((code_index, code)) = iter.next() {
                    style = display::font::style_from_marker_code(code).unwrap_or(style);
                    run_start = code_index + code.len_utf8();
                } else {
                    run_start = index + ch.len_utf8();
                }
            }
            if run_start < run.len() {
                cursor_x = self.draw_text(
                    fb,
                    &run[run_start..],
                    line.size,
                    line.weight,
                    style,
                    cursor_x,
                    line.baseline_y,
                )?;
            }
        }
        Some(cursor_x)
    }

    /// `draw_justified_line` for a line holding inline images, an image
    /// counting as a word.
    #[allow(clippy::too_many_arguments)]
    fn draw_justified_inline_line(
        &mut self,
        fb: &mut Framebuffer,
        line: &InlineLine<'_>,
        text: &str,
        default_style: FontStyle,
        x: i16,
        right: i16,
        draw_image: &mut dyn FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    ) -> Option<i16> {
        let (size, weight) = (line.size, line.weight);
        let gaps = ui::reading::justify_gap_count(text);
        let natural = self.inline_ink_width(text, size, weight, default_style);
        let overhang = self.hanging_overhang(text, size, weight, default_style);
        let Some(extra) = ui::reading::justify_inline_extra(x, natural, right + overhang, gaps)
        else {
            return self.draw_inline_styled_line(fb, line, text, default_style, x, draw_image);
        };
        let mut gap_index = 0usize;
        let mut cursor_x = x;
        let completed = ui::reading::walk_styled_words(text, default_style, |step| {
            let next = match step {
                ui::reading::StyledWordStep::Word(word, style) => {
                    self.draw_inline_styled_line(fb, line, word, style, cursor_x, draw_image)
                }
                ui::reading::StyledWordStep::Gap(style) => self
                    .draw_text(fb, " ", size, weight, style, cursor_x, line.baseline_y)
                    .map(|after_space| {
                        let step_x =
                            after_space + ui::reading::justified_gap_extra(extra, gaps, gap_index);
                        gap_index += 1;
                        step_x
                    }),
            };
            match next {
                Some(next_x) => {
                    cursor_x = next_x;
                    true
                }
                None => false,
            }
        });
        completed.then_some(cursor_x)
    }

    /// `styled_ink_width` for a line holding inline images, each image
    /// measuring its width.
    fn inline_ink_width(
        &mut self,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
    ) -> i16 {
        let mut ink = CustomInkCursor::new();
        let mut style = default_style;
        for piece in inline_pieces(text) {
            let run = match piece {
                InlinePiece::Image(token) => {
                    ink.push_object(token.width);
                    continue;
                }
                InlinePiece::Text(run) => run,
            };
            let mut chars = run.chars();
            while let Some(ch) = chars.next() {
                if ch == STYLE_MARKER {
                    if let Some(code) = chars.next() {
                        ink.reset_pair();
                        style = display::font::style_from_marker_code(code).unwrap_or(style);
                    }
                    continue;
                }
                if let Some(face) = custom_face(self.source, size, weight, style) {
                    ink.push_char(self, face, ch);
                }
            }
        }
        ink.width()
    }

    fn styled_ink_width(
        &mut self,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
    ) -> i16 {
        let mut ink = CustomInkCursor::new();
        let mut style = default_style;
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    ink.reset_pair();
                    style = display::font::style_from_marker_code(code).unwrap_or(style);
                }
                continue;
            }
            if let Some(face) = custom_face(self.source, size, weight, style) {
                ink.push_char(self, face, ch);
            }
        }
        ink.width()
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        fb: &mut Framebuffer,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        style: FontStyle,
        x: i16,
        baseline_y: i16,
    ) -> Option<i16> {
        let face = custom_face(self.source, size, weight, style)?;
        let mut cursor_fp = (x as i32) << 4;
        let mut previous = None;
        for ch in text.chars() {
            let (drawn, metric) = self.metric_for_char(face, ch)?;
            if let Some(left) = previous {
                cursor_fp += self.kerning_adjust_fp(face, left, drawn) as i32;
            }
            let x = fixed_round(cursor_fp);
            self.draw_glyph_bitmap(fb, face, metric, x, baseline_y)?;
            cursor_fp += metric.advance_fp as i32;
            previous = Some(drawn);
        }
        Some(fixed_round(cursor_fp))
    }

    fn hanging_overhang(
        &mut self,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
    ) -> i16 {
        let Some((ch, last_style)) = ui::reading::hanging_punctuation_tail(text, default_style)
        else {
            return 0;
        };
        let Some(face) = custom_face(self.source, size, weight, last_style) else {
            return 0;
        };
        let Some((_, metric)) = self.metric_for_char(face, ch) else {
            return 0;
        };
        let width = fixed_round(metric.advance_fp as i32).max(metric.width as i16);
        ui::reading::hanging_punctuation_overhang_for_width(ch, width)
    }

    fn metric_for_char(&mut self, face: FontPackFaceRecord, ch: char) -> Option<(u16, PackGlyph)> {
        let identity = self.source.custom_font_identity();
        self.cache.fill_and_lookup(self.file, identity, face, ch)
    }

    fn kerning_adjust_fp(&mut self, face: FontPackFaceRecord, left: u16, right: u16) -> i16 {
        let identity = self.source.custom_font_identity();
        self.cache
            .fill_and_lookup_kerning(self.file, identity, face, left, right)
    }

    fn draw_glyph_bitmap(
        &mut self,
        fb: &mut Framebuffer,
        face: FontPackFaceRecord,
        metric: PackGlyph,
        x: i16,
        baseline_y: i16,
    ) -> Option<()> {
        let row_bytes = (metric.width as usize).div_ceil(8);
        if row_bytes > MAX_ROW_BYTES {
            return None;
        }
        let glyph_x = x + metric.x_offset as i16;
        let glyph_y = baseline_y + metric.y_offset as i16;
        let glyph_len = row_bytes.checked_mul(metric.height as usize)?;
        if glyph_len > MAX_GLYPH_BYTES || glyph_len > usize::from(metric.len) {
            return None;
        }
        let offset = face.bitmap_offset.checked_add(metric.offset)?;
        let file = self.file;
        let bitmap = self
            .bitmaps
            .get_or_load(self.bitmap_key, offset, glyph_len, |bytes| {
                file.seek_from_start(offset).ok()?;
                read_full(file, bytes)
            })?;
        paint_pack_glyph(
            fb,
            bitmap,
            row_bytes,
            metric.width as usize,
            metric.height as usize,
            glyph_x as i32,
            glyph_y as i32,
        );
        Some(())
    }
}

/// Paint a pack glyph black with its top-left pixel at frame (`x`, `y`):
/// `bitmap` holds `height` rows of `row_bytes` bytes, MSB first, and bits
/// past `width` are ignored. The painter takes rows of up to 56 columns
/// whole, so wider glyphs go in column strips.
fn paint_pack_glyph(
    fb: &mut Framebuffer,
    bitmap: &[u8],
    row_bytes: usize,
    width: usize,
    height: usize,
    x: i32,
    y: i32,
) {
    let mut first = 0;
    while first < width {
        let count = (width - first).min(56);
        let mut painter =
            GlyphPainter::new(fb, x + first as i32, y, count as u32, height as u32, false);
        for row in 0..height {
            let bytes = &bitmap[row * row_bytes..(row + 1) * row_bytes];
            painter.row(row as u32, pack_row_bits(bytes, first, count));
        }
        painter.finish();
        first += count;
    }
}

/// Columns `first..first + count` (`count` 1..=56) of a 1 bpp row, MSB
/// first in a `u64`.
fn pack_row_bits(row: &[u8], first: usize, count: usize) -> u64 {
    let shift = first % 8;
    let mut word = 0u64;
    for k in 0..(shift + count).div_ceil(8) {
        let byte = row.get(first / 8 + k).copied().unwrap_or(0);
        word |= (byte as u64) << (56 - 8 * k);
    }
    (word << shift) & (u64::MAX << (64 - count))
}

fn custom_face(
    source: &ReaderStore,
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> Option<FontPackFaceRecord> {
    let size_px = match size {
        FontSize::Small => FONT_PACK_SIZE_SMALL,
        FontSize::Medium => FONT_PACK_SIZE_MEDIUM,
        FontSize::Large => FONT_PACK_SIZE_LARGE,
    };
    let style = match (weight, style) {
        (FontWeight::Normal, FontStyle::Regular) => FONT_PACK_FACE_REGULAR,
        (FontWeight::Normal, FontStyle::Italic) => FONT_PACK_FACE_ITALIC,
        (FontWeight::Normal, FontStyle::Bold) => FONT_PACK_FACE_BOLD,
        (FontWeight::Normal, FontStyle::BoldItalic) => FONT_PACK_FACE_BOLD_ITALIC,
        (FontWeight::Heavy, FontStyle::Regular | FontStyle::Bold) => FONT_PACK_FACE_BOLD,
        (FontWeight::Heavy, FontStyle::Italic | FontStyle::BoldItalic) => {
            FONT_PACK_FACE_BOLD_ITALIC
        }
    };
    source.custom_font_face(size_px, style)
}

fn metric<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    face: FontPackFaceRecord,
    codepoint: u16,
) -> Option<PackGlyph>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let index = font_pack_codepoint_index(codepoint)?;
    if index >= face.metric_count as usize {
        return None;
    }
    let offset = face
        .metrics_offset
        .checked_add((index * FONT_PACK_METRIC_BYTES) as u32)?;
    let mut bytes = [0u8; FONT_PACK_METRIC_BYTES];
    file.seek_from_start(offset).ok()?;
    read_full(file, &mut bytes)?;
    Some(decode_metric(&bytes))
}

fn decode_metric(bytes: &[u8; FONT_PACK_METRIC_BYTES]) -> PackGlyph {
    PackGlyph {
        offset: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        len: u16::from_le_bytes([bytes[4], bytes[5]]),
        width: bytes[6],
        height: bytes[7],
        x_offset: bytes[8] as i8,
        y_offset: bytes[9] as i8,
        advance_fp: u16::from_le_bytes([bytes[10], bytes[11]]),
    }
}

fn read_full<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    mut buf: &mut [u8],
) -> Option<()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    while !buf.is_empty() {
        let read = file.read(buf).ok()?;
        if read == 0 {
            return None;
        }
        let tmp = buf;
        buf = &mut tmp[read..];
    }
    Some(())
}

#[derive(Clone, Copy, Debug, Default)]
struct CustomInkCursor {
    advance_fp: i32,
    right: i16,
    previous: Option<u16>,
}

impl CustomInkCursor {
    const fn new() -> Self {
        Self {
            advance_fp: 0,
            right: 0,
            previous: None,
        }
    }

    fn push_char<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
        &mut self,
        font: &mut CustomFontFile<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
        face: FontPackFaceRecord,
        ch: char,
    ) where
        D: embedded_sdmmc::BlockDevice,
        T: TimeSource,
    {
        let Some((drawn, metric)) = font.metric_for_char(face, ch) else {
            self.advance_fp += 8 << 4;
            self.right = self.right.max(fixed_ceil(self.advance_fp));
            self.previous = Some(b'?' as u16);
            return;
        };
        if let Some(left) = self.previous {
            self.advance_fp += font.kerning_adjust_fp(face, left, drawn) as i32;
        }
        let advance = fixed_round(self.advance_fp);
        let glyph_right = advance + metric.x_offset as i16 + metric.width as i16;
        self.right = self.right.max(glyph_right);
        self.advance_fp += metric.advance_fp as i32;
        self.previous = Some(drawn);
    }

    fn reset_pair(&mut self) {
        self.previous = None;
    }

    /// An inline image `width` columns wide.
    fn push_object(&mut self, width: u16) {
        let left = fixed_round(self.advance_fp);
        self.right = self.right.max(left.saturating_add(width as i16));
        self.advance_fp += i32::from(width) << 4;
        self.previous = None;
    }

    fn width(&self) -> i16 {
        self.right.max(fixed_ceil(self.advance_fp))
    }
}

/// What drawing a line's inline images in the custom face needs.
struct InlineLine<'a> {
    images: &'a ui::reading::InlineImages,
    size: FontSize,
    weight: FontWeight,
    baseline_y: i16,
}

#[cfg(test)]
mod tests {
    use super::*;
    use display::fb::FbFrame;

    /// The per-bit loop the painter replaced: `set_pixel` per ink pixel,
    /// nothing left of or above the frame.
    fn reference(
        fb: &mut Framebuffer,
        bitmap: &[u8],
        row_bytes: usize,
        width: usize,
        x: i32,
        y: i32,
    ) {
        for (row, bytes) in bitmap.chunks(row_bytes).enumerate() {
            for column in 0..width {
                if bytes[column / 8] & (0x80 >> (column % 8)) != 0 {
                    let (px, py) = (x + column as i32, y + row as i32);
                    if px >= 0 && py >= 0 {
                        fb.set_pixel(px as usize, py as usize, false);
                    }
                }
            }
        }
    }

    #[test]
    fn pack_glyphs_paint_like_the_per_bit_loop_in_every_frame() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for frame in [
            FbFrame::Native,
            FbFrame::Landscape,
            FbFrame::LandscapeFlipped,
            FbFrame::Portrait,
        ] {
            let mut painted = Framebuffer::new();
            let mut expected = Framebuffer::new();
            painted.set_frame(frame);
            expected.set_frame(frame);
            let (fw, fh) = (painted.frame_width() as i32, painted.frame_height() as i32);
            for width in [1usize, 7, 8, 9, 24, 31, 33, 56, 57, 64, 100, 255] {
                let row_bytes = width.div_ceil(8);
                let height = 1 + (next() % 40) as usize;
                // Random ink, with the padding bits set too: they must not
                // draw.
                let bitmap: std::vec::Vec<u8> =
                    (0..row_bytes * height).map(|_| next() as u8).collect();
                for (x, y) in [
                    (37, 41),
                    ((next() % 300) as i32, (next() % 300) as i32),
                    (-(width as i32) / 2, 50),
                    (fw - width as i32 / 2, 60),
                    (30, -(height as i32) / 2),
                    (40, fh - height as i32 / 2),
                    (fw + 3, fh + 3),
                ] {
                    paint_pack_glyph(&mut painted, &bitmap, row_bytes, width, height, x, y);
                    reference(&mut expected, &bitmap, row_bytes, width, x, y);
                    assert!(
                        painted.bytes()[..] == expected.bytes()[..],
                        "{frame:?} width {width} at ({x}, {y})"
                    );
                }
            }
        }
    }
}
