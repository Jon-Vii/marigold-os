// The submodule paths are spelled out so a host test can include this file
// by `#[path]` (`ui/tests/custom_font_styles.rs`): a file loaded that way
// looks for its submodules beside itself, not in `custom_font/`.
#[cfg(feature = "bench-serial")]
#[path = "custom_font/bench.rs"]
pub(crate) mod bench;

use crate::reader_store::ReaderStore;
use display::fb::{Framebuffer, GlyphPainter};
use display::font::{
    fixed_ceil, fixed_round, FontSize, FontStyle, FontWeight, GlyphMetric, STYLE_MARKER,
};
use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use proto::cache::PageRecord;
use proto::font_pack::{
    font_pack_codepoint_index, FontPackFaceRecord, FONT_PACK_DIR, FONT_PACK_FACE_BOLD,
    FONT_PACK_FACE_BOLD_ITALIC, FONT_PACK_FACE_ITALIC, FONT_PACK_FACE_REGULAR, FONT_PACK_FILE,
    FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL,
};
use proto::image::token::{inline_pieces, InlinePiece};
use proto::text::TextAlign;

// Both submodules are named by path, so that host tests (and rustfmt)
// find them from a test that includes this file.
#[path = "custom_font/bitmap_cache.rs"]
mod bitmap_cache;
use bitmap_cache::BitmapCache;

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
// Enough to retain a multilingual paragraph's working set without consuming
// the X3's tightly budgeted main-stack gap in static RAM.
const NON_ASCII_METRIC_SLOTS: usize = 16;

/// RAM cache of the printable-ASCII metric rows for custom font faces.
///
/// Line measurement during a cold book build calls into the pack once per
/// character of the whole book; without this cache each call was a
/// directory walk, a file open, a seek, and a 12-byte read. A slot fills
/// once per face from an open pack file and then serves the overwhelming
/// majority of characters from RAM; non-ASCII falls through to the
/// per-char read path. Slots are keyed by pack identity plus the face's
/// metric-table offset (unique per size and style within a pack), so a
/// changed pack or size misses and refills naturally.
pub(crate) struct MetricCache {
    slots: [MetricSlot; METRIC_CACHE_SLOTS],
    next_evict: usize,
    non_ascii: [NonAsciiMetricSlot; NON_ASCII_METRIC_SLOTS],
    next_non_ascii_evict: usize,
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
    offset: usize,
    len: usize,
    width: u8,
    height: u8,
    x_offset: i8,
    y_offset: i8,
    advance_fp: u16,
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
    key: Option<(u64, u32, u16)>,
    metric: PackGlyph,
}

const EMPTY_PACK_GLYPH: PackGlyph = PackGlyph {
    offset: 0,
    len: 0,
    width: 0,
    height: 0,
    x_offset: 0,
    y_offset: 0,
    advance_fp: 0,
};

const EMPTY_NON_ASCII_SLOT: NonAsciiMetricSlot = NonAsciiMetricSlot {
    key: None,
    metric: EMPTY_PACK_GLYPH,
};

impl MetricCache {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [EMPTY_METRIC_SLOT; METRIC_CACHE_SLOTS],
            next_evict: 0,
            non_ascii: [EMPTY_NON_ASCII_SLOT; NON_ASCII_METRIC_SLOTS],
            next_non_ascii_evict: 0,
        }
    }

    fn ascii_index(ch: char) -> Option<usize> {
        let code = ch as u32;
        (code >= ASCII_FIRST as u32 && code <= ASCII_LAST as u32)
            .then(|| (code - ASCII_FIRST as u32) as usize)
    }

    /// Serve a cached ASCII metric without touching the card. `None` means
    /// the caller must open the pack: non-ASCII char or unfilled face.
    fn lookup(&self, identity: u64, face: FontPackFaceRecord, ch: char) -> Option<PackGlyph> {
        if Self::ascii_index(ch).is_none() {
            let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
            return self
                .non_ascii
                .iter()
                .find(|slot| slot.key == Some((identity, face.metrics_offset, codepoint)))
                .map(|slot| slot.metric);
        }
        let index = Self::ascii_index(ch)?;
        let key = (identity, face.metrics_offset);
        self.slots
            .iter()
            .find(|slot| slot.key == Some(key))
            .map(|slot| decode_metric(&slot.records[index]))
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
    ) -> Option<PackGlyph>
    where
        D: embedded_sdmmc::BlockDevice,
        T: TimeSource,
    {
        let Some(index) = Self::ascii_index(ch) else {
            let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
            let key = (identity, face.metrics_offset, codepoint);
            if let Some(slot) = self.non_ascii.iter().find(|slot| slot.key == Some(key)) {
                return Some(slot.metric);
            }
            let metric = metric_for_char(file, face, ch)?;
            let slot_index = self
                .non_ascii
                .iter()
                .position(|slot| slot.key.is_none())
                .unwrap_or_else(|| {
                    let evict = self.next_non_ascii_evict;
                    self.next_non_ascii_evict =
                        (self.next_non_ascii_evict + 1) % NON_ASCII_METRIC_SLOTS;
                    evict
                });
            self.non_ascii[slot_index] = NonAsciiMetricSlot {
                key: Some(key),
                metric,
            };
            return Some(metric);
        };
        let key = (identity, face.metrics_offset);
        if let Some(slot) = self.slots.iter().find(|slot| slot.key == Some(key)) {
            return Some(decode_metric(&slot.records[index]));
        }
        if (face.metric_count as usize) < ASCII_METRIC_COUNT {
            return metric_for_char(file, face, ch);
        }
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
        Some(decode_metric(&slot.records[index]))
    }
}

/// Draws one page of reading-body blocks in the custom face, as
/// `ui::reading::draw_reading_page_body` does in a built-in one: image
/// blocks go to `draw_image` with their placement, and their text (an
/// image token) is never drawn; so do the images inside a line, where they
/// stand among its text. False when the face cannot draw a line, which
/// leaves the page part-drawn for the caller to redo.
// Keep the temporary bitmap working set out of the deeper EPUB build stack.
#[inline(never)]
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
    page: PageRecord,
    mut draw_image: impl FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !source.custom_font_available() {
        return false;
    }
    let Some(xteink) = root.open_dir(proto::cache::CACHE_ROOT_DIR).ok() else {
        return false;
    };
    let Some(fonts) = xteink.open_dir(FONT_PACK_DIR).ok() else {
        return false;
    };
    let Some(file) = fonts.open_file_in_dir(FONT_PACK_FILE, Mode::ReadOnly).ok() else {
        return false;
    };
    let mut font = CustomFontFile {
        file: &file,
        source,
        cache,
        bitmaps: BitmapCache::new(),
    };
    let settings = source.type_settings();
    let page_box = ui::reading::ReadingBlocks::page_box(source);
    let mut ok = true;
    ui::reading::for_each_drawable_block(source, page, |block| {
        if let Some(image) = block.image {
            draw_image(fb, &image);
            return true;
        }
        if block.record.has_inline_images() {
            let images = ui::reading::InlineImages::for_line(source, block.record);
            ok = font
                .draw_inline_line(fb, &images, &block, page_box, &mut draw_image)
                .is_some();
            return ok;
        }
        if block.record.line_count != 1 {
            ok = false;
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
            ok = false;
            return false;
        }
        true
    });
    ok
}

/// Measure a whole styled text run while keeping one font-pack handle open.
/// Pagination feeds many short XHTML chunks through this path, so the handle
/// reuse removes the former open/seek/close cycle for every cache miss.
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
    text: &str,
    mut visit: impl FnMut(FontStyle, Option<GlyphMetric>),
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(xteink) = root.open_dir(proto::cache::CACHE_ROOT_DIR) else {
        visit_missing_metrics(text, default_style, &mut visit);
        return;
    };
    let Ok(fonts) = xteink.open_dir(FONT_PACK_DIR) else {
        visit_missing_metrics(text, default_style, &mut visit);
        return;
    };
    let Ok(file) = fonts.open_file_in_dir(FONT_PACK_FILE, Mode::ReadOnly) else {
        visit_missing_metrics(text, default_style, &mut visit);
        return;
    };
    let identity = source.custom_font_identity();
    let mut style = default_style;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            if let Some(code) = chars.next() {
                style = display::font::style_from_marker_code(code).unwrap_or(style);
            }
            continue;
        }
        let glyph = custom_face(source, size, weight, style)
            .and_then(|face| cache.fill_and_lookup(&file, identity, face, ch));
        visit(style, glyph.map(|glyph| glyph.metric()));
    }
}

fn visit_missing_metrics(
    text: &str,
    default_style: FontStyle,
    visit: &mut impl FnMut(FontStyle, Option<GlyphMetric>),
) {
    let mut style = default_style;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            if let Some(code) = chars.next() {
                style = display::font::style_from_marker_code(code).unwrap_or(style);
            }
        } else {
            visit(style, None);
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
    bitmaps: BitmapCache,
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
        for ch in text.chars() {
            let x = fixed_round(cursor_fp);
            let metric = self.metric_for_char(face, ch)?;
            self.draw_glyph_bitmap(fb, face, metric, x, baseline_y)?;
            cursor_fp += metric.advance_fp as i32;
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
        let Some(metric) = self.metric_for_char(face, ch) else {
            return 0;
        };
        let width = fixed_round(metric.advance_fp as i32).max(metric.width as i16);
        ui::reading::hanging_punctuation_overhang_for_width(ch, width)
    }

    fn metric_for_char(&mut self, face: FontPackFaceRecord, ch: char) -> Option<PackGlyph> {
        let identity = self.source.custom_font_identity();
        if let Some(metric) = self.cache.lookup(identity, face, ch) {
            return Some(metric);
        }
        self.cache.fill_and_lookup(self.file, identity, face, ch)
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
        if glyph_len > MAX_GLYPH_BYTES || glyph_len > metric.len {
            return None;
        }
        let offset = face.bitmap_offset.checked_add(metric.offset as u32)?;
        let file = self.file;
        let bitmap = self.bitmaps.get_or_load(
            self.source.custom_font_identity(),
            offset,
            glyph_len,
            |bytes| {
                file.seek_from_start(offset).ok()?;
                read_full(file, bytes)
            },
        )?;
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

fn metric_for_char<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    face: FontPackFaceRecord,
    ch: char,
) -> Option<PackGlyph>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let codepoint = if ch as u32 > u16::MAX as u32 {
        b'?' as u16
    } else {
        ch as u16
    };
    metric(file, face, codepoint)
        .or_else(|| {
            display::font::superscript_fallback_digit(codepoint)
                .and_then(|digit| metric(file, face, digit))
        })
        .or_else(|| metric(file, face, b'?' as u16))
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
        offset: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize,
        len: u16::from_le_bytes([bytes[4], bytes[5]]) as usize,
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
}

impl CustomInkCursor {
    const fn new() -> Self {
        Self {
            advance_fp: 0,
            right: 0,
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
        let Some(metric) = font.metric_for_char(face, ch) else {
            self.advance_fp += 8 << 4;
            self.right = self.right.max(fixed_ceil(self.advance_fp));
            return;
        };
        let advance = fixed_round(self.advance_fp);
        let glyph_right = advance + metric.x_offset as i16 + metric.width as i16;
        self.right = self.right.max(glyph_right);
        self.advance_fp += metric.advance_fp as i32;
    }

    fn reset_pair(&mut self) {}

    /// An inline image `width` columns wide.
    fn push_object(&mut self, width: u16) {
        let left = fixed_round(self.advance_fp);
        self.right = self.right.max(left.saturating_add(width as i16));
        self.advance_fp += i32::from(width) << 4;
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
