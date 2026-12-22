//! Zero-install client-side custom typeface studio for MarigoldOS.
//!
//! Rasterizes user-supplied `.ttf` / `.otf` faces with `ttf-parser` and
//! `ab_glyph_rasterizer` into deterministic 1-bit bitmaps, extracts real
//! `kern` and OpenType `GPOS` PairPos kerning pairs, renders live 1-bit e-ink
//! reading previews at 19 / 22 / 26 px, and encodes byte-for-byte valid
//! `X4FT` v1 `.FNT` packs verified against `proto::font_pack`.

use std::collections::{BTreeMap, HashMap};

use ab_glyph_rasterizer::{point, Rasterizer};
use proto::font_pack::{
    FONT_PACK_CODEPOINT_COUNT, FONT_PACK_FACE_BOLD, FONT_PACK_FACE_BOLD_ITALIC,
    FONT_PACK_FACE_ITALIC, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_FACE_REGULAR,
    FONT_PACK_HEADER_BYTES, FONT_PACK_KERNING_BYTES, FONT_PACK_MAGIC, FONT_PACK_MAX_NAME_BYTES,
    FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL,
    FONT_PACK_VERSION,
};
use ttf_parser::{Face, GlyphId, OutlineBuilder, Tag};

const PAPER: [u8; 3] = [238, 236, 226];
const INK: [u8; 3] = [22, 22, 20];
const RULE_INK: [u8; 3] = [196, 192, 180];

#[cfg(test)]
pub const DEFAULT_THRESHOLD: u8 = 128;
#[cfg(test)]
pub const DEFAULT_ITALIC_THRESHOLD: u8 = 104;

const ADVANCE_SCALE: f32 = 16.0;
const MIN_KERNING_ADJUST_FP: i32 = 8;
const MAX_KERNING_ENTRIES: usize = 1024;
const MAX_ROW_BYTES: usize = 32;
const MAX_GLYPH_BYTES: usize = 512;

/// Built-in reading sizes: `(size_px, line_height, baseline)`.
/// Matches `tools/build_font_pack.py` so custom typefaces share the same grid.
pub const SIZES: [(u8, u8, u8); 3] = [
    (FONT_PACK_SIZE_SMALL, 26, 20),
    (FONT_PACK_SIZE_MEDIUM, 30, 23),
    (FONT_PACK_SIZE_LARGE, 36, 27),
];

/// Exact 1,631 codepoint ranges matching `proto::font_pack::FONT_PACK_RANGES`.
pub const RANGES: [(u16, u16); 10] = [
    (0x0020, 0x007E), // Basic Latin
    (0x00A0, 0x024F), // Latin-1, Latin Extended-A/B
    (0x0370, 0x03FF), // Greek and Coptic
    (0x0400, 0x04FF), // Cyrillic
    (0x1E00, 0x1EFF), // Latin Extended Additional
    (0x2000, 0x206F), // General Punctuation
    (0x20A0, 0x20CF), // Currency Symbols
    (0x2100, 0x214F), // Letterlike Symbols
    (0x2190, 0x21FF), // Arrows
    (0x25A0, 0x25FF), // Geometric Shapes
];

/// Kerning codepoints matching `tools/font_module.py::KERNING_CODEPOINTS`.
fn is_kerning_codepoint(cp: u16) -> bool {
    (0x0020..=0x007E).contains(&cp)
        || matches!(
            cp,
            0x2018 | 0x2019 | 0x201C | 0x201D | 0x2013 | 0x2014 | 0x2026
        )
}

pub fn all_codepoints() -> Vec<u16> {
    let mut cps = Vec::with_capacity(usize::from(FONT_PACK_CODEPOINT_COUNT));
    for (start, end) in RANGES {
        for cp in start..=end {
            cps.push(cp);
        }
    }
    cps
}

/// Extract a human-readable family name from raw `.ttf`/`.otf` bytes.
pub fn extract_family_name(bytes: &[u8]) -> Option<String> {
    let face = Face::parse(bytes, 0).ok()?;
    let mut fallback = None;
    for name in face.names() {
        // Prefer typographic family (16), then font family (1).
        if name.name_id == ttf_parser::name_id::TYPOGRAPHIC_FAMILY {
            if let Some(s) = name.to_string() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(truncate_utf8(trimmed, FONT_PACK_MAX_NAME_BYTES));
                }
            }
        } else if name.name_id == ttf_parser::name_id::FAMILY && fallback.is_none() {
            if let Some(s) = name.to_string() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    fallback = Some(truncate_utf8(trimmed, FONT_PACK_MAX_NAME_BYTES));
                }
            }
        }
    }
    fallback
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Validate raw `.ttf` / `.otf` bytes. Returns the detected family name on success.
pub fn validate_font(bytes: &[u8]) -> Result<String, String> {
    let face = Face::parse(bytes, 0).map_err(|_| "Not a valid TTF/OTF font file".to_string())?;
    if face.units_per_em() == 0 {
        return Err("Font has zero unitsPerEm".to_string());
    }
    Ok(extract_family_name(bytes).unwrap_or_else(|| "Custom".to_string()))
}

#[derive(Clone, Debug)]
struct RasterizedGlyph {
    width: u8,
    height: u8,
    x_offset: i8,
    y_offset: i8,
    advance_fp: u16,
    rows: Vec<u8>,
}

enum Segment {
    Line([f32; 2], [f32; 2]),
    Quad([f32; 2], [f32; 2], [f32; 2]),
    Cubic([f32; 2], [f32; 2], [f32; 2], [f32; 2]),
}

struct OutlineCollector {
    scale: f32,
    start: [f32; 2],
    curr: [f32; 2],
    has_point: bool,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    segments: Vec<Segment>,
}

impl OutlineCollector {
    fn new(scale: f32) -> Self {
        Self {
            scale,
            start: [0.0, 0.0],
            curr: [0.0, 0.0],
            has_point: false,
            min_x: f32::INFINITY,
            min_y: f32::INFINITY,
            max_x: f32::NEG_INFINITY,
            max_y: f32::NEG_INFINITY,
            segments: Vec::new(),
        }
    }

    fn pt(&self, x: f32, y: f32) -> [f32; 2] {
        [x * self.scale, -y * self.scale]
    }

    fn include(&mut self, p: [f32; 2]) {
        if !p[0].is_finite() || !p[1].is_finite() {
            return;
        }
        self.has_point = true;
        self.min_x = self.min_x.min(p[0]);
        self.min_y = self.min_y.min(p[1]);
        self.max_x = self.max_x.max(p[0]);
        self.max_y = self.max_y.max(p[1]);
    }
}

impl OutlineBuilder for OutlineCollector {
    fn move_to(&mut self, x: f32, y: f32) {
        let p = self.pt(x, y);
        self.start = p;
        self.curr = p;
        self.include(p);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.pt(x, y);
        self.include(p);
        self.segments.push(Segment::Line(self.curr, p));
        self.curr = p;
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let c = self.pt(x1, y1);
        let p = self.pt(x, y);
        self.include(c);
        self.include(p);
        self.segments.push(Segment::Quad(self.curr, c, p));
        self.curr = p;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let c1 = self.pt(x1, y1);
        let c2 = self.pt(x2, y2);
        let p = self.pt(x, y);
        self.include(c1);
        self.include(c2);
        self.include(p);
        self.segments.push(Segment::Cubic(self.curr, c1, c2, p));
        self.curr = p;
    }

    fn close(&mut self) {
        if self.curr != self.start {
            self.segments.push(Segment::Line(self.curr, self.start));
            self.curr = self.start;
        }
    }
}

fn rasterize_glyph(face: &Face<'_>, cp: u16, size_px: u8, threshold: u8) -> RasterizedGlyph {
    let ch = char::from_u32(u32::from(cp)).unwrap_or('?');
    let glyph_id = face.glyph_index(ch).unwrap_or(GlyphId(0));
    let upem = f32::from(face.units_per_em().max(1));
    let scale = f32::from(size_px) / upem;
    let advance_px = f32::from(face.glyph_hor_advance(glyph_id).unwrap_or(0)) * scale;
    let advance_fp = ((advance_px * ADVANCE_SCALE).round() as i32)
        .clamp(ADVANCE_SCALE as i32, i32::from(u16::MAX)) as u16;

    let mut collector = OutlineCollector::new(scale);
    if face.outline_glyph(glyph_id, &mut collector).is_none()
        || collector.segments.is_empty()
        || !collector.has_point
    {
        return RasterizedGlyph {
            width: 0,
            height: 0,
            x_offset: 0,
            y_offset: 0,
            advance_fp,
            rows: Vec::new(),
        };
    }

    let x0 = (collector.min_x.floor() as i32).saturating_sub(1);
    let y0 = (collector.min_y.floor() as i32).saturating_sub(1);
    let x1 = (collector.max_x.ceil() as i32).saturating_add(1);
    let y1 = (collector.max_y.ceil() as i32).saturating_add(1);
    let box_w = (x1 - x0).clamp(0, 128) as usize;
    let box_h = (y1 - y0).clamp(0, 128) as usize;
    if box_w == 0 || box_h == 0 {
        return RasterizedGlyph {
            width: 0,
            height: 0,
            x_offset: 0,
            y_offset: 0,
            advance_fp,
            rows: Vec::new(),
        };
    }

    let dx = -x0 as f32;
    let dy = -y0 as f32;
    let mut rasterizer = Rasterizer::new(box_w, box_h);
    for seg in &collector.segments {
        match *seg {
            Segment::Line(a, b) => {
                rasterizer.draw_line(point(a[0] + dx, a[1] + dy), point(b[0] + dx, b[1] + dy));
            }
            Segment::Quad(a, c, b) => {
                rasterizer.draw_quad(
                    point(a[0] + dx, a[1] + dy),
                    point(c[0] + dx, c[1] + dy),
                    point(b[0] + dx, b[1] + dy),
                );
            }
            Segment::Cubic(a, c1, c2, b) => {
                rasterizer.draw_cubic(
                    point(a[0] + dx, a[1] + dy),
                    point(c1[0] + dx, c1[1] + dy),
                    point(c2[0] + dx, c2[1] + dy),
                    point(b[0] + dx, b[1] + dy),
                );
            }
        }
    }

    let cutoff = threshold.max(1);
    let mut mask = vec![false; box_w * box_h];
    let mut trim_left = box_w;
    let mut trim_top = box_h;
    let mut trim_right = 0usize;
    let mut trim_bottom = 0usize;
    let mut any_ink = false;

    rasterizer.for_each_pixel_2d(|x, y, cov| {
        let alpha = (cov.clamp(0.0, 1.0) * 255.0).round() as u8;
        if alpha >= cutoff {
            let xi = x as usize;
            let yi = y as usize;
            if xi < box_w && yi < box_h {
                mask[yi * box_w + xi] = true;
                any_ink = true;
                trim_left = trim_left.min(xi);
                trim_top = trim_top.min(yi);
                trim_right = trim_right.max(xi);
                trim_bottom = trim_bottom.max(yi);
            }
        }
    });

    if !any_ink {
        return RasterizedGlyph {
            width: 0,
            height: 0,
            x_offset: 0,
            y_offset: 0,
            advance_fp,
            rows: Vec::new(),
        };
    }

    let width = (trim_right - trim_left + 1).min(MAX_ROW_BYTES * 8).min(255);
    let row_bytes = width.div_ceil(8);
    let max_h = (MAX_GLYPH_BYTES / row_bytes.max(1)).min(255);
    let height = (trim_bottom - trim_top + 1).min(max_h);

    let mut rows = Vec::with_capacity(row_bytes * height);
    for y in 0..height {
        let mut byte = 0u8;
        let mut bits = 0u8;
        for x in 0..width {
            if mask[(trim_top + y) * box_w + (trim_left + x)] {
                byte |= 0x80 >> bits;
            }
            bits += 1;
            if bits == 8 {
                rows.push(byte);
                byte = 0;
                bits = 0;
            }
        }
        if bits > 0 {
            rows.push(byte);
        }
    }

    let x_offset = (x0 + trim_left as i32).clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8;
    let y_offset = (y0 + trim_top as i32).clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8;

    RasterizedGlyph {
        width: width as u8,
        height: height as u8,
        x_offset,
        y_offset,
        advance_fp,
        rows,
    }
}

// ---------------------------------------------------------------------------
// OpenType kern + GPOS PairPos kerning extractor (matching tools/fontgen_common.py)

fn read_be_u16(data: &[u8], off: usize) -> Option<u16> {
    let end = off.checked_add(2)?;
    let b = data.get(off..end)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

fn read_be_i16(data: &[u8], off: usize) -> Option<i16> {
    read_be_u16(data, off).map(|v| v as i16)
}

fn read_be_u32(data: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let b = data.get(off..end)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn parse_kern_table(data: &[u8], adjustments: &mut HashMap<(u16, u16), i16>) {
    let Some(version) = read_be_u16(data, 0) else {
        return;
    };
    if version != 0 {
        return;
    }
    let Some(count) = read_be_u16(data, 2) else {
        return;
    };
    let mut pos = 4usize;
    for _ in 0..count {
        let Some(length) = pos
            .checked_add(2)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            break;
        };
        let Some(coverage) = pos.checked_add(4).and_then(|o| read_be_u16(data, o)) else {
            break;
        };
        let Some(sub_end) = pos.checked_add(length) else {
            break;
        };
        if length < 6 || sub_end > data.len() {
            break;
        }
        let fmt = coverage >> 8;
        let horizontal = (coverage & 1) != 0;
        if fmt == 0 && horizontal {
            if let Some(pair_count) = pos.checked_add(6).and_then(|o| read_be_u16(data, o)) {
                if let Some(mut pair_pos) = pos.checked_add(14) {
                    let max_pairs = sub_end.saturating_sub(pair_pos) / 6;
                    for _ in 0..usize::from(pair_count).min(max_pairs) {
                        let (Some(left), Some(right), Some(val)) = (
                            read_be_u16(data, pair_pos),
                            pair_pos.checked_add(2).and_then(|o| read_be_u16(data, o)),
                            pair_pos.checked_add(4).and_then(|o| read_be_i16(data, o)),
                        ) else {
                            break;
                        };
                        if val != 0 {
                            adjustments.insert((left, right), val);
                        }
                        pair_pos = match pair_pos.checked_add(6) {
                            Some(next) => next,
                            None => break,
                        };
                    }
                }
            }
        }
        pos = sub_end;
    }
}

fn parse_coverage(
    data: &[u8],
    base: usize,
    interesting_glyphs: &HashMap<u16, Vec<u16>>,
) -> Vec<(usize, u16)> {
    let Some(fmt) = read_be_u16(data, base) else {
        return Vec::new();
    };
    let mut glyphs = Vec::new();
    if fmt == 1 {
        let Some(count) = base
            .checked_add(2)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            return glyphs;
        };
        let Some(list_start) = base.checked_add(4) else {
            return glyphs;
        };
        let max_count = data.len().saturating_sub(list_start) / 2;
        for i in 0..count.min(max_count) {
            let Some(off) = list_start.checked_add(i * 2) else {
                break;
            };
            let Some(g) = read_be_u16(data, off) else {
                break;
            };
            if interesting_glyphs.contains_key(&g) {
                glyphs.push((i, g));
            }
        }
    } else if fmt == 2 {
        let Some(count) = base
            .checked_add(2)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            return glyphs;
        };
        let Some(mut pos) = base.checked_add(4) else {
            return glyphs;
        };
        let max_count = data.len().saturating_sub(pos) / 6;
        for _ in 0..count.min(max_count) {
            let (Some(start), Some(end), Some(start_cov_idx)) = (
                read_be_u16(data, pos),
                pos.checked_add(2).and_then(|o| read_be_u16(data, o)),
                pos.checked_add(4).and_then(|o| read_be_u16(data, o)),
            ) else {
                break;
            };
            if start <= end {
                for &g in interesting_glyphs.keys() {
                    if (start..=end).contains(&g) {
                        let cov_idx = usize::from(start_cov_idx) + usize::from(g - start);
                        glyphs.push((cov_idx, g));
                    }
                }
            }
            pos = match pos.checked_add(6) {
                Some(next) => next,
                None => break,
            };
        }
    }
    glyphs
}

fn parse_class_def(
    data: &[u8],
    base: usize,
    interesting_glyphs: &HashMap<u16, Vec<u16>>,
) -> HashMap<u16, u16> {
    let mut classes = HashMap::new();
    let Some(fmt) = read_be_u16(data, base) else {
        return classes;
    };
    if fmt == 1 {
        let (Some(start), Some(count)) = (
            base.checked_add(2).and_then(|o| read_be_u16(data, o)),
            base.checked_add(4)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from),
        ) else {
            return classes;
        };
        let Some(list_start) = base.checked_add(6) else {
            return classes;
        };
        let max_count = data.len().saturating_sub(list_start) / 2;
        for i in 0..count.min(max_count) {
            let Some(g) = start.checked_add(i as u16) else {
                break;
            };
            if !interesting_glyphs.contains_key(&g) {
                continue;
            }
            let Some(cls) = list_start
                .checked_add(i * 2)
                .and_then(|o| read_be_u16(data, o))
            else {
                break;
            };
            classes.insert(g, cls);
        }
    } else if fmt == 2 {
        let Some(count) = base
            .checked_add(2)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            return classes;
        };
        let Some(mut pos) = base.checked_add(4) else {
            return classes;
        };
        let max_count = data.len().saturating_sub(pos) / 6;
        for _ in 0..count.min(max_count) {
            let (Some(start), Some(end), Some(cls)) = (
                read_be_u16(data, pos),
                pos.checked_add(2).and_then(|o| read_be_u16(data, o)),
                pos.checked_add(4).and_then(|o| read_be_u16(data, o)),
            ) else {
                break;
            };
            if start <= end {
                for &g in interesting_glyphs.keys() {
                    if (start..=end).contains(&g) {
                        classes.insert(g, cls);
                    }
                }
            }
            pos = match pos.checked_add(6) {
                Some(next) => next,
                None => break,
            };
        }
    }
    classes
}

fn value_record_size(fmt: u16) -> usize {
    let mut size = 0usize;
    for bit in 0..8 {
        if (fmt & (1 << bit)) != 0 {
            size += 2;
        }
    }
    size
}

fn read_x_advance(data: &[u8], offset: usize, fmt: u16) -> i16 {
    let mut pos = offset;
    for bit in 0..8 {
        if (fmt & (1 << bit)) == 0 {
            continue;
        }
        if bit == 2 {
            return read_be_i16(data, pos).unwrap_or(0);
        }
        pos = match pos.checked_add(2) {
            Some(next) => next,
            None => return 0,
        };
    }
    0
}

fn parse_gpos_pair_subtable(
    data: &[u8],
    sub: usize,
    interesting_glyphs: &HashMap<u16, Vec<u16>>,
    adjustments: &mut HashMap<(u16, u16), i16>,
) {
    let (Some(pos_format), Some(cov_off), Some(vf1), Some(vf2)) = (
        read_be_u16(data, sub),
        sub.checked_add(2)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from),
        sub.checked_add(4).and_then(|o| read_be_u16(data, o)),
        sub.checked_add(6).and_then(|o| read_be_u16(data, o)),
    ) else {
        return;
    };
    let size1 = value_record_size(vf1);
    let size2 = value_record_size(vf2);
    let Some(cov_base) = sub.checked_add(cov_off) else {
        return;
    };
    let coverage = parse_coverage(data, cov_base, interesting_glyphs);

    if pos_format == 1 {
        let Some(pair_set_count) = sub
            .checked_add(8)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            return;
        };
        let Some(offsets_start) = sub.checked_add(10) else {
            return;
        };
        let max_sets = data.len().saturating_sub(offsets_start) / 2;
        let bound_sets = pair_set_count.min(max_sets);
        let entry_size = 2 + size1 + size2;
        for (first_index, first) in coverage {
            if first_index >= bound_sets {
                continue;
            }
            let Some(ps_off) = offsets_start
                .checked_add(first_index * 2)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from)
            else {
                continue;
            };
            let Some(pair_set) = sub.checked_add(ps_off) else {
                continue;
            };
            let Some(pair_count) = read_be_u16(data, pair_set).map(usize::from) else {
                continue;
            };
            let Some(mut pos) = pair_set.checked_add(2) else {
                continue;
            };
            let max_pairs = data.len().saturating_sub(pos) / entry_size;
            for _ in 0..pair_count.min(max_pairs) {
                let Some(second) = read_be_u16(data, pos) else {
                    break;
                };
                if interesting_glyphs.contains_key(&second) {
                    if let Some(val_pos) = pos.checked_add(2) {
                        let value = read_x_advance(data, val_pos, vf1);
                        if value != 0 {
                            adjustments.insert((first, second), value);
                        }
                    }
                }
                pos = match pos.checked_add(entry_size) {
                    Some(next) => next,
                    None => break,
                };
            }
        }
    } else if pos_format == 2 {
        let (Some(cd1_off), Some(cd2_off), Some(c1_count), Some(c2_count)) = (
            sub.checked_add(8)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from),
            sub.checked_add(10)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from),
            sub.checked_add(12)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from),
            sub.checked_add(14)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from),
        ) else {
            return;
        };
        let cell_size = size1 + size2;
        if cell_size == 0 || c1_count == 0 || c2_count == 0 {
            return;
        }
        let (Some(cd1_base), Some(cd2_base), Some(matrix_start)) = (
            sub.checked_add(cd1_off),
            sub.checked_add(cd2_off),
            sub.checked_add(16),
        ) else {
            return;
        };
        if matrix_start >= data.len() {
            return;
        }
        let Some(row_bytes) = c2_count.checked_mul(cell_size) else {
            return;
        };

        let class_def1 = parse_class_def(data, cd1_base, interesting_glyphs);
        let class_def2 = parse_class_def(data, cd2_base, interesting_glyphs);
        let mut glyphs_by_c1: HashMap<u16, Vec<u16>> = HashMap::new();
        let mut glyphs_by_c2: HashMap<u16, Vec<u16>> = HashMap::new();
        for (_, glyph) in coverage {
            let cls = class_def1.get(&glyph).copied().unwrap_or(0);
            if usize::from(cls) < c1_count {
                glyphs_by_c1.entry(cls).or_default().push(glyph);
            }
        }
        for (&glyph, &cls) in &class_def2 {
            if usize::from(cls) < c2_count {
                glyphs_by_c2.entry(cls).or_default().push(glyph);
            }
        }
        // Only probe populated (c1, c2) cells for interesting kerning glyphs
        // so corrupt c1_count/c2_count headers cannot cause an O(65535^2) DoS.
        for (&c1, g1s) in &glyphs_by_c1 {
            let Some(row_start) = usize::from(c1)
                .checked_mul(row_bytes)
                .and_then(|off| matrix_start.checked_add(off))
            else {
                continue;
            };
            if row_start >= data.len() {
                continue;
            }
            for (&c2, g2s) in &glyphs_by_c2 {
                let Some(pos) = usize::from(c2)
                    .checked_mul(cell_size)
                    .and_then(|off| row_start.checked_add(off))
                else {
                    continue;
                };
                if pos
                    .checked_add(cell_size)
                    .is_none_or(|end| end > data.len())
                {
                    continue;
                }
                let value = read_x_advance(data, pos, vf1);
                if value != 0 {
                    for &first in g1s {
                        for &second in g2s {
                            adjustments.insert((first, second), value);
                        }
                    }
                }
            }
        }
    }
}

fn parse_gpos_table(
    data: &[u8],
    interesting_glyphs: &HashMap<u16, Vec<u16>>,
    adjustments: &mut HashMap<(u16, u16), i16>,
) {
    let (Some(fl_off), Some(ll_off)) = (
        read_be_u16(data, 6).map(usize::from),
        read_be_u16(data, 8).map(usize::from),
    ) else {
        return;
    };
    let Some(feature_count) = read_be_u16(data, fl_off).map(usize::from) else {
        return;
    };
    let Some(fl_records_start) = fl_off.checked_add(2) else {
        return;
    };
    let max_features = data.len().saturating_sub(fl_records_start) / 6;
    let mut lookup_indices: Vec<u16> = Vec::new();
    for i in 0..feature_count.min(max_features) {
        let Some(rec) = fl_records_start.checked_add(i * 6) else {
            break;
        };
        let Some(tag) = rec.checked_add(4).and_then(|end| data.get(rec..end)) else {
            break;
        };
        if tag != b"kern" {
            continue;
        }
        let Some(feat_off) = rec
            .checked_add(4)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            continue;
        };
        let Some(feature) = fl_off.checked_add(feat_off) else {
            continue;
        };
        let Some(count) = feature
            .checked_add(2)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            continue;
        };
        let Some(list_start) = feature.checked_add(4) else {
            continue;
        };
        let max_lookups = data.len().saturating_sub(list_start) / 2;
        for j in 0..count.min(max_lookups) {
            if let Some(idx) = list_start
                .checked_add(j * 2)
                .and_then(|o| read_be_u16(data, o))
            {
                lookup_indices.push(idx);
            }
        }
    }
    lookup_indices.sort_unstable();
    lookup_indices.dedup();

    let Some(lookup_count) = read_be_u16(data, ll_off).map(usize::from) else {
        return;
    };
    let Some(ll_offsets_start) = ll_off.checked_add(2) else {
        return;
    };
    for lookup_index in lookup_indices {
        let idx = usize::from(lookup_index);
        if idx >= lookup_count {
            continue;
        }
        let Some(l_off) = ll_offsets_start
            .checked_add(idx * 2)
            .and_then(|o| read_be_u16(data, o))
            .map(usize::from)
        else {
            continue;
        };
        let Some(lookup) = ll_off.checked_add(l_off) else {
            continue;
        };
        let (Some(lookup_type), Some(subtable_count)) = (
            read_be_u16(data, lookup),
            lookup
                .checked_add(4)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from),
        ) else {
            continue;
        };
        if lookup_type != 2 && lookup_type != 9 {
            continue;
        }
        let Some(sub_offsets_start) = lookup.checked_add(6) else {
            continue;
        };
        let max_subs = data.len().saturating_sub(sub_offsets_start) / 2;
        for i in 0..subtable_count.min(max_subs) {
            let Some(s_off) = sub_offsets_start
                .checked_add(i * 2)
                .and_then(|o| read_be_u16(data, o))
                .map(usize::from)
            else {
                break;
            };
            let Some(mut sub) = lookup.checked_add(s_off) else {
                continue;
            };
            if lookup_type == 9 {
                let (Some(ext_fmt), Some(ext_type), Some(ext_off)) = (
                    read_be_u16(data, sub),
                    sub.checked_add(2).and_then(|o| read_be_u16(data, o)),
                    sub.checked_add(4)
                        .and_then(|o| read_be_u32(data, o))
                        .and_then(|v| usize::try_from(v).ok()),
                ) else {
                    continue;
                };
                if ext_fmt != 1 || ext_type != 2 {
                    continue;
                }
                let Some(next) = sub.checked_add(ext_off) else {
                    continue;
                };
                if next >= data.len() {
                    continue;
                }
                sub = next;
            }
            parse_gpos_pair_subtable(data, sub, interesting_glyphs, adjustments);
        }
    }
}

#[cfg(test)]
pub(crate) fn parse_gpos_table_for_test(
    data: &[u8],
    interesting_glyphs: &HashMap<u16, Vec<u16>>,
) -> HashMap<(u16, u16), i16> {
    let mut adjustments = HashMap::new();
    parse_gpos_table(data, interesting_glyphs, &mut adjustments);
    adjustments
}

fn extract_kerning_entries(face: &Face<'_>, cps: &[u16], size_px: u8) -> Vec<(u16, u16, i16)> {
    let upem = f64::from(face.units_per_em().max(1));
    let mut cps_by_glyph: HashMap<u16, Vec<u16>> = HashMap::new();
    for &cp in cps {
        if !is_kerning_codepoint(cp) {
            continue;
        }
        let Some(ch) = char::from_u32(u32::from(cp)) else {
            continue;
        };
        if let Some(glyph) = face.glyph_index(ch) {
            cps_by_glyph.entry(glyph.0).or_default().push(cp);
        }
    }
    if cps_by_glyph.is_empty() {
        return Vec::new();
    }

    let raw = face.raw_face();
    let mut adjustments: HashMap<(u16, u16), i16> = HashMap::new();
    if let Some(kern) = raw.table(Tag::from_bytes(b"kern")) {
        parse_kern_table(kern, &mut adjustments);
    }
    if let Some(gpos) = raw.table(Tag::from_bytes(b"GPOS")) {
        parse_gpos_table(gpos, &cps_by_glyph, &mut adjustments);
    }

    let mut unique: BTreeMap<(u16, u16), i16> = BTreeMap::new();
    let scale = f64::from(size_px) * f64::from(ADVANCE_SCALE) / upem;
    for ((left_glyph, right_glyph), value) in adjustments {
        let adjust_fp = (f64::from(value) * scale).round() as i32;
        if adjust_fp.abs() < MIN_KERNING_ADJUST_FP {
            continue;
        }
        let clamped = adjust_fp.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        if let (Some(lefts), Some(rights)) = (
            cps_by_glyph.get(&left_glyph),
            cps_by_glyph.get(&right_glyph),
        ) {
            for &left in lefts {
                for &right in rights {
                    unique.insert((left, right), clamped);
                }
            }
        }
    }

    let mut entries: Vec<(u16, u16, i16)> = unique
        .into_iter()
        .map(|((left, right), adj)| (left, right, adj))
        .collect();
    entries.sort_by(|a, b| {
        b.2.unsigned_abs()
            .cmp(&a.2.unsigned_abs())
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    entries.truncate(MAX_KERNING_ENTRIES);
    entries.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    entries
}

// ---------------------------------------------------------------------------
// RFC 7693 BLAKE2s (8-byte digest) for X4FT pack identity hash

const BLAKE2S_IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const BLAKE2S_SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

fn blake2s_g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

fn blake2s_compress(h: &mut [u32; 8], block: &[u8; 64], t: u64, last: bool) {
    let mut m = [0u32; 16];
    for i in 0..16 {
        m[i] = u32::from_le_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    let mut v = [0u32; 16];
    v[..8].copy_from_slice(h);
    v[8..16].copy_from_slice(&BLAKE2S_IV);
    v[12] ^= t as u32;
    v[13] ^= (t >> 32) as u32;
    if last {
        v[14] = !v[14];
    }
    for s in &BLAKE2S_SIGMA {
        blake2s_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2s_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2s_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2s_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2s_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2s_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2s_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2s_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// Exact match for `struct.unpack("<Q", hashlib.blake2s(data, digest_size=8).digest())[0]`.
pub fn blake2s_64(data: &[u8]) -> u64 {
    let mut h = BLAKE2S_IV;
    // Parameter block word 0: fanout=1, depth=1, digest_len=8, key_len=0.
    h[0] ^= 0x0101_0008;

    let mut offset = 0usize;
    let mut t = 0u64;
    while data.len().saturating_sub(offset) > 64 {
        let mut block = [0u8; 64];
        block.copy_from_slice(&data[offset..offset + 64]);
        t += 64;
        blake2s_compress(&mut h, &block, t, false);
        offset += 64;
    }
    let rem = &data[offset..];
    let mut block = [0u8; 64];
    block[..rem.len()].copy_from_slice(rem);
    t += rem.len() as u64;
    blake2s_compress(&mut h, &block, t, true);

    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&h[0].to_le_bytes());
    out[4..8].copy_from_slice(&h[1].to_le_bytes());
    u64::from_le_bytes(out)
}

// ---------------------------------------------------------------------------
// X4FT v1 pack builder

struct SourceSlot<'a> {
    style: u8,
    bytes: &'a [u8],
    synthetic: bool,
}

impl SourceSlot<'_> {
    fn threshold(&self, upright_threshold: u8, italic_threshold: u8) -> u8 {
        if matches!(
            self.style,
            FONT_PACK_FACE_ITALIC | FONT_PACK_FACE_BOLD_ITALIC
        ) && !self.synthetic
        {
            italic_threshold
        } else {
            upright_threshold
        }
    }
}

struct BuiltFace {
    size_px: u8,
    line_height: u8,
    baseline: u8,
    style: u8,
    synthetic: bool,
    metrics: Vec<u8>,
    bitmap: Vec<u8>,
    kerning: Vec<u8>,
}

/// Build a byte-for-byte valid `X4FT` v1 `.FNT` pack from raw TTF/OTF buffers.
pub fn build_font_pack(
    name: &str,
    regular: &[u8],
    italic: Option<&[u8]>,
    bold: Option<&[u8]>,
    bold_italic: Option<&[u8]>,
    upright_threshold: u8,
    italic_threshold: u8,
) -> Result<Vec<u8>, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Display name must not be empty".to_string());
    }
    let name_bytes = trimmed.as_bytes();
    if name_bytes.len() > FONT_PACK_MAX_NAME_BYTES {
        return Err(format!(
            "Display name is {} bytes; max is {}",
            name_bytes.len(),
            FONT_PACK_MAX_NAME_BYTES
        ));
    }

    // Validate all provided faces upfront.
    let _ = Face::parse(regular, 0).map_err(|_| "Regular font is not a valid TTF/OTF")?;
    if let Some(bytes) = italic {
        let _ = Face::parse(bytes, 0).map_err(|_| "Italic font is not a valid TTF/OTF")?;
    }
    if let Some(bytes) = bold {
        let _ = Face::parse(bytes, 0).map_err(|_| "Bold font is not a valid TTF/OTF")?;
    }
    if let Some(bytes) = bold_italic {
        let _ = Face::parse(bytes, 0).map_err(|_| "Bold Italic font is not a valid TTF/OTF")?;
    }

    let bold_bytes = bold.unwrap_or(regular);
    let italic_bytes = italic.unwrap_or(regular);
    let bold_italic_bytes = bold_italic.unwrap_or(bold_bytes);

    let sources = [
        SourceSlot {
            style: FONT_PACK_FACE_REGULAR,
            bytes: regular,
            synthetic: false,
        },
        SourceSlot {
            style: FONT_PACK_FACE_ITALIC,
            bytes: italic_bytes,
            synthetic: italic.is_none(),
        },
        SourceSlot {
            style: FONT_PACK_FACE_BOLD,
            bytes: bold_bytes,
            synthetic: bold.is_none(),
        },
        SourceSlot {
            style: FONT_PACK_FACE_BOLD_ITALIC,
            bytes: bold_italic_bytes,
            synthetic: bold_italic.is_none(),
        },
    ];

    let cps = all_codepoints();
    debug_assert_eq!(cps.len(), usize::from(FONT_PACK_CODEPOINT_COUNT));

    let mut built_faces = Vec::with_capacity(SIZES.len() * sources.len());
    for (size_px, line_height, baseline) in SIZES {
        for source in &sources {
            let face = Face::parse(source.bytes, 0).map_err(|_| "Failed to parse font face")?;
            let threshold = source.threshold(upright_threshold, italic_threshold);
            let mut metrics = Vec::with_capacity(cps.len() * FONT_PACK_METRIC_BYTES);
            let mut bitmap = Vec::new();
            for &cp in &cps {
                let g = rasterize_glyph(&face, cp, size_px, threshold);
                let offset = bitmap.len() as u32;
                let len = g.rows.len() as u16;
                metrics.extend_from_slice(&offset.to_le_bytes());
                metrics.extend_from_slice(&len.to_le_bytes());
                metrics.push(g.width);
                metrics.push(g.height);
                metrics.push(g.x_offset as u8);
                metrics.push(g.y_offset as u8);
                metrics.extend_from_slice(&g.advance_fp.to_le_bytes());
                bitmap.extend_from_slice(&g.rows);
            }

            let kern_pairs = extract_kerning_entries(&face, &cps, size_px);
            let mut kerning = Vec::with_capacity(kern_pairs.len() * FONT_PACK_KERNING_BYTES);
            for (left, right, adjust_fp) in kern_pairs {
                kerning.extend_from_slice(&left.to_le_bytes());
                kerning.extend_from_slice(&right.to_le_bytes());
                kerning.extend_from_slice(&adjust_fp.to_le_bytes());
            }

            built_faces.push(BuiltFace {
                size_px,
                line_height,
                baseline,
                style: source.style,
                synthetic: source.synthetic,
                metrics,
                bitmap,
                kerning,
            });
        }
    }

    let face_table_offset = FONT_PACK_HEADER_BYTES as u32;
    let codepoints_offset =
        face_table_offset + (built_faces.len() * FONT_PACK_FACE_RECORD_BYTES) as u32;
    let name_offset = codepoints_offset + (cps.len() * 2) as u32;
    let data_offset = name_offset + name_bytes.len() as u32;

    let mut face_records = Vec::with_capacity(built_faces.len() * FONT_PACK_FACE_RECORD_BYTES);
    let mut data = Vec::new();
    for face in &built_faces {
        let metrics_offset = data_offset + data.len() as u32;
        data.extend_from_slice(&face.metrics);
        let bitmap_offset = data_offset + data.len() as u32;
        data.extend_from_slice(&face.bitmap);
        let kerning_offset = data_offset + data.len() as u32;
        data.extend_from_slice(&face.kerning);

        let flags: u32 = u32::from(face.synthetic);
        let mut rec = [0u8; FONT_PACK_FACE_RECORD_BYTES];
        rec[0] = face.size_px;
        rec[1] = face.style;
        rec[2] = face.line_height;
        rec[3] = face.baseline;
        rec[4..8].copy_from_slice(&flags.to_le_bytes());
        rec[8..12].copy_from_slice(&metrics_offset.to_le_bytes());
        rec[12..16]
            .copy_from_slice(&((face.metrics.len() / FONT_PACK_METRIC_BYTES) as u32).to_le_bytes());
        rec[16..20].copy_from_slice(&bitmap_offset.to_le_bytes());
        rec[20..24].copy_from_slice(&(face.bitmap.len() as u32).to_le_bytes());
        rec[24..28].copy_from_slice(&kerning_offset.to_le_bytes());
        rec[28..32].copy_from_slice(
            &((face.kerning.len() / FONT_PACK_KERNING_BYTES) as u32).to_le_bytes(),
        );
        face_records.extend_from_slice(&rec);
    }

    let total_len = data_offset + data.len() as u32;
    let mut style_bits: u16 = 0;
    for source in &sources {
        if !source.synthetic {
            style_bits |= 1u16 << source.style;
        }
    }

    let mut out = Vec::with_capacity(total_len as usize);
    let mut header = [0u8; FONT_PACK_HEADER_BYTES];
    header[0..4].copy_from_slice(FONT_PACK_MAGIC);
    header[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    header[8..12].copy_from_slice(&total_len.to_le_bytes());
    // [12..20] holds identity hash, zeroed during hashing.
    header[20..22].copy_from_slice(&(built_faces.len() as u16).to_le_bytes());
    header[22..24].copy_from_slice(&(cps.len() as u16).to_le_bytes());
    header[24..26].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    header[26..28].copy_from_slice(&style_bits.to_le_bytes());
    header[28..32].copy_from_slice(&face_table_offset.to_le_bytes());
    header[32..36].copy_from_slice(&codepoints_offset.to_le_bytes());
    header[36..40].copy_from_slice(&name_offset.to_le_bytes());
    header[40..44].copy_from_slice(&data_offset.to_le_bytes());

    out.extend_from_slice(&header);
    out.extend_from_slice(&face_records);
    for &cp in &cps {
        out.extend_from_slice(&cp.to_le_bytes());
    }
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(&data);

    let identity = blake2s_64(&out);
    out[12..20].copy_from_slice(&identity.to_le_bytes());
    Ok(out)
}

// ---------------------------------------------------------------------------
// Live 1-bit e-ink preview renderer

/// Stateful studio session held inside WASM so the browser uploads font files
/// once, then tweaks thresholds / preview modes at interactive speed.
pub struct FontStudio {
    regular: Option<Vec<u8>>,
    italic: Option<Vec<u8>>,
    bold: Option<Vec<u8>>,
    bold_italic: Option<Vec<u8>>,
    detected_name: String,
    preview_rgba: Vec<u8>,
    preview_w: usize,
    preview_h: usize,
    built_pack: Vec<u8>,
    last_error: String,
}

impl FontStudio {
    pub fn new() -> Self {
        Self {
            regular: None,
            italic: None,
            bold: None,
            bold_italic: None,
            detected_name: String::new(),
            preview_rgba: Vec::new(),
            preview_w: 0,
            preview_h: 0,
            built_pack: Vec::new(),
            last_error: String::new(),
        }
    }

    pub fn set_face(&mut self, style: u8, bytes: &[u8]) -> bool {
        self.last_error.clear();
        if bytes.is_empty() {
            match style {
                FONT_PACK_FACE_REGULAR => {
                    self.regular = None;
                    self.detected_name.clear();
                }
                FONT_PACK_FACE_ITALIC => self.italic = None,
                FONT_PACK_FACE_BOLD => self.bold = None,
                FONT_PACK_FACE_BOLD_ITALIC => self.bold_italic = None,
                _ => return false,
            }
            return true;
        }
        match validate_font(bytes) {
            Ok(name) => {
                match style {
                    FONT_PACK_FACE_REGULAR => {
                        self.regular = Some(bytes.to_vec());
                        self.detected_name = name;
                    }
                    FONT_PACK_FACE_ITALIC => self.italic = Some(bytes.to_vec()),
                    FONT_PACK_FACE_BOLD => self.bold = Some(bytes.to_vec()),
                    FONT_PACK_FACE_BOLD_ITALIC => self.bold_italic = Some(bytes.to_vec()),
                    _ => return false,
                }
                true
            }
            Err(err) => {
                self.last_error = err;
                false
            }
        }
    }

    pub fn detected_name(&self) -> &str {
        &self.detected_name
    }

    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    pub fn preview_rgba(&self) -> &[u8] {
        &self.preview_rgba
    }

    pub fn built_pack(&self) -> &[u8] {
        &self.built_pack
    }

    pub fn build_pack(&mut self, name: &str, upright_threshold: u8, italic_threshold: u8) -> bool {
        self.last_error.clear();
        let Some(regular) = self.regular.as_deref() else {
            self.last_error = "Upload a Regular .ttf or .otf face first".to_string();
            return false;
        };
        match build_font_pack(
            name,
            regular,
            self.italic.as_deref(),
            self.bold.as_deref(),
            self.bold_italic.as_deref(),
            upright_threshold,
            italic_threshold,
        ) {
            Ok(pack) => {
                self.built_pack = pack;
                true
            }
            Err(err) => {
                self.last_error = err;
                false
            }
        }
    }

    /// Render a live 1-bit e-ink reading preview into `self.preview_rgba`.
    /// `mode`:
    /// - `0`: All 3 reading sizes (19 / 22 / 26 px) with Regular, Italic, Bold, Bold Italic
    /// - `1`: Full page at 19 px (Small)
    /// - `2`: Full page at 22 px (Medium)
    /// - `3`: Full page at 26 px (Large)
    pub fn render_preview(
        &mut self,
        width: usize,
        height: usize,
        upright_threshold: u8,
        italic_threshold: u8,
        mode: u32,
        display_name: &str,
    ) -> bool {
        self.last_error.clear();
        let Some(regular_bytes) = self.regular.as_deref() else {
            self.last_error = "Upload a Regular .ttf or .otf face first".to_string();
            return false;
        };
        let width = width.clamp(320, 960);
        let height = height.clamp(240, 960);
        self.preview_w = width;
        self.preview_h = height;
        self.preview_rgba.resize(width * height * 4, 255);

        let mut canvas = PreviewCanvas::new(&mut self.preview_rgba, width, height);
        canvas.clear(PAPER);

        let bold_bytes = self.bold.as_deref().unwrap_or(regular_bytes);
        let italic_bytes = self.italic.as_deref().unwrap_or(regular_bytes);
        let bi_bytes = self.bold_italic.as_deref().unwrap_or(bold_bytes);

        let face_bytes = [regular_bytes, italic_bytes, bold_bytes, bi_bytes];
        let synthetic = [
            false,
            self.italic.is_none(),
            self.bold.is_none(),
            self.bold_italic.is_none(),
        ];

        let mut faces: Vec<Face<'_>> = Vec::with_capacity(4);
        for &bytes in &face_bytes {
            match Face::parse(bytes, 0) {
                Ok(f) => faces.push(f),
                Err(_) => {
                    self.last_error = "Failed to parse uploaded font face".to_string();
                    return false;
                }
            }
        }

        let thresholds = [
            upright_threshold,
            if synthetic[1] {
                upright_threshold
            } else {
                italic_threshold
            },
            upright_threshold,
            if synthetic[3] {
                upright_threshold
            } else {
                italic_threshold
            },
        ];

        let mut cache = PreviewGlyphCache::new(&faces, thresholds);
        let title = if display_name.trim().is_empty() {
            "Custom Typeface"
        } else {
            display_name.trim()
        };

        let margin_x = 34i32;
        let max_x = width as i32 - margin_x;

        match mode {
            1..=3 => {
                let (size_px, line_height, baseline) = SIZES[(mode - 1) as usize];
                let lh = i32::from(line_height);
                let mut y = 26 + i32::from(baseline);

                // Chapter heading in Bold
                cache.draw_centered_line(
                    &mut canvas,
                    size_px,
                    FONT_PACK_FACE_BOLD,
                    &format!("CHAPTER I — {title}"),
                    width as i32 / 2,
                    y,
                );
                y += lh + 10;

                // Hairline divider
                canvas.hline(
                    margin_x + 40,
                    max_x - 40,
                    y - i32::from(baseline) - 4,
                    RULE_INK,
                );

                // Rich multi-style book paragraphs
                let paragraphs: &[&[(u8, &str)]] = &[
                    &[
                        (
                            FONT_PACK_FACE_REGULAR,
                            "“Begin at the beginning,” the King said, very gravely, “and go on till you come to the end: then stop.” ",
                        ),
                        (
                            FONT_PACK_FACE_ITALIC,
                            "Across the quiet paper, thin italic stems and delicate serifs hold their weight without breaking into hairlines.",
                        ),
                    ],
                    &[
                        (
                            FONT_PACK_FACE_REGULAR,
                            "Fine-press typography balances ink density, kerning pairs like ",
                        ),
                        (FONT_PACK_FACE_BOLD, "AV, To, We, Ty, Va"),
                        (
                            FONT_PACK_FACE_REGULAR,
                            ", and crisp punctuation—em-dashes, curly quotes, ellipses… ",
                        ),
                        (
                            FONT_PACK_FACE_BOLD_ITALIC,
                            "Bold Italic emphasis stands out cleanly beside roman body text.",
                        ),
                    ],
                    &[
                        (
                            FONT_PACK_FACE_REGULAR,
                            "1234567890 · Café, naïve, résumé, über, Æsop — ",
                        ),
                        (
                            FONT_PACK_FACE_ITALIC,
                            "The quick brown fox jumps over a lazy dog at exact 1-bit panel resolution.",
                        ),
                    ],
                ];

                for (p_idx, runs) in paragraphs.iter().enumerate() {
                    let indent = if p_idx == 0 { 0 } else { i32::from(size_px) };
                    y = cache.draw_wrapped_runs(
                        &mut canvas,
                        size_px,
                        runs,
                        margin_x,
                        max_x,
                        indent,
                        y,
                        lh,
                        height as i32 - 34,
                    );
                    y += 8;
                    if y > height as i32 - 34 {
                        break;
                    }
                }

                // Footer page indicator
                let size_label = match mode {
                    1 => "Small · 19 px",
                    2 => "Medium · 22 px",
                    _ => "Large · 26 px",
                };
                cache.draw_line(
                    &mut canvas,
                    FONT_PACK_SIZE_SMALL,
                    FONT_PACK_FACE_REGULAR,
                    &format!(
                        "{title}  ·  {size_label}  ·  T {upright_threshold}/{italic_threshold}"
                    ),
                    margin_x,
                    height as i32 - 12,
                    max_x,
                );
            }
            _ => {
                // Specimen mode: all 3 reading sizes (19 / 22 / 26 px) with all 4 styles
                let mut y = 20i32;
                for (idx, &(size_px, line_height, baseline)) in SIZES.iter().enumerate() {
                    let lh = i32::from(line_height);
                    if idx > 0 {
                        canvas.hline(margin_x, max_x, y - 4, RULE_INK);
                        y += 10;
                    }
                    let tag = match size_px {
                        19 => "19 px · Small",
                        22 => "22 px · Medium",
                        _ => "26 px · Large",
                    };
                    let base_y = y + i32::from(baseline);
                    // Line 1: Bold label + Regular body + kerning showcase
                    let runs1: &[(u8, &str)] = &[
                        (FONT_PACK_FACE_BOLD, tag),
                        (
                            FONT_PACK_FACE_REGULAR,
                            " — “Away! AV To We Ty” The quick brown fox jumps over 123 lazy dogs.",
                        ),
                    ];
                    let next_y = cache.draw_wrapped_runs(
                        &mut canvas,
                        size_px,
                        runs1,
                        margin_x,
                        max_x,
                        0,
                        base_y,
                        lh,
                        base_y + lh + 2,
                    );
                    // Line 2: Italic + Bold Italic
                    let runs2: &[(u8, &str)] = &[
                        (
                            FONT_PACK_FACE_ITALIC,
                            "Italic stems stay crisp on e-ink without hairlines; ",
                        ),
                        (
                            FONT_PACK_FACE_BOLD_ITALIC,
                            "Bold Italic carries clear emphasis.",
                        ),
                    ];
                    let after_y = cache.draw_wrapped_runs(
                        &mut canvas,
                        size_px,
                        runs2,
                        margin_x,
                        max_x,
                        0,
                        next_y,
                        lh,
                        next_y + lh + 2,
                    );
                    y = after_y - i32::from(baseline) + 12;
                    if y > height as i32 - 30 {
                        break;
                    }
                }
                cache.draw_line(
                    &mut canvas,
                    FONT_PACK_SIZE_SMALL,
                    FONT_PACK_FACE_REGULAR,
                    &format!(
                        "{title} · {}×{} 1-bit · Upright {upright_threshold} / Italic {italic_threshold}",
                        width, height
                    ),
                    margin_x,
                    height as i32 - 10,
                    max_x,
                );
            }
        }
        true
    }
}

struct PreviewCanvas<'a> {
    rgba: &'a mut [u8],
    width: usize,
    height: usize,
}

impl<'a> PreviewCanvas<'a> {
    fn new(rgba: &'a mut [u8], width: usize, height: usize) -> Self {
        Self {
            rgba,
            width,
            height,
        }
    }

    fn clear(&mut self, color: [u8; 3]) {
        for px in self.rgba.chunks_exact_mut(4) {
            px[0] = color[0];
            px[1] = color[1];
            px[2] = color[2];
            px[3] = 255;
        }
    }

    fn set_pixel(&mut self, x: i32, y: i32, color: [u8; 3]) {
        if x < 0 || y < 0 || (x as usize) >= self.width || (y as usize) >= self.height {
            return;
        }
        let off = (y as usize * self.width + x as usize) * 4;
        self.rgba[off] = color[0];
        self.rgba[off + 1] = color[1];
        self.rgba[off + 2] = color[2];
        self.rgba[off + 3] = 255;
    }

    fn hline(&mut self, x0: i32, x1: i32, y: i32, color: [u8; 3]) {
        for x in x0..=x1 {
            self.set_pixel(x, y, color);
        }
    }

    fn blit_glyph(&mut self, glyph: &RasterizedGlyph, pen_x: i32, baseline_y: i32) {
        let gx = pen_x + i32::from(glyph.x_offset);
        let gy = baseline_y + i32::from(glyph.y_offset);
        let w = usize::from(glyph.width);
        let h = usize::from(glyph.height);
        let row_bytes = w.div_ceil(8);
        for row in 0..h {
            for col in 0..w {
                let byte = glyph.rows[row * row_bytes + (col / 8)];
                if (byte & (0x80 >> (col & 7))) != 0 {
                    self.set_pixel(gx + col as i32, gy + row as i32, INK);
                }
            }
        }
    }
}

struct PreviewGlyphCache<'a> {
    faces: &'a [Face<'a>],
    thresholds: [u8; 4],
    glyphs: HashMap<(u8, u8, u16), RasterizedGlyph>,
    kerning: HashMap<(u8, u8), HashMap<(u16, u16), i16>>,
}

impl<'a> PreviewGlyphCache<'a> {
    fn new(faces: &'a [Face<'a>], thresholds: [u8; 4]) -> Self {
        Self {
            faces,
            thresholds,
            glyphs: HashMap::new(),
            kerning: HashMap::new(),
        }
    }

    fn glyph(&mut self, size_px: u8, style: u8, cp: u16) -> &RasterizedGlyph {
        let idx = usize::from(style).min(3);
        let threshold = self.thresholds[idx];
        let face = &self.faces[idx];
        self.glyphs
            .entry((size_px, style, cp))
            .or_insert_with(|| rasterize_glyph(face, cp, size_px, threshold))
    }

    fn kern_fp(&mut self, size_px: u8, style: u8, left: u16, right: u16) -> i16 {
        let idx = usize::from(style).min(3);
        let face = &self.faces[idx];
        let table = self.kerning.entry((size_px, style)).or_insert_with(|| {
            let cps: Vec<u16> = (0x20u16..=0x7Eu16)
                .chain([0x2018, 0x2019, 0x201C, 0x201D, 0x2013, 0x2014, 0x2026])
                .collect();
            extract_kerning_entries(face, &cps, size_px)
                .into_iter()
                .map(|(l, r, a)| ((l, r), a))
                .collect()
        });
        table.get(&(left, right)).copied().unwrap_or(0)
    }

    fn measure_word_fp(&mut self, size_px: u8, style: u8, word: &str) -> i32 {
        let mut adv_fp = 0i32;
        let mut prev: Option<u16> = None;
        for ch in word.chars() {
            let cp = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
            if let Some(l) = prev {
                adv_fp += i32::from(self.kern_fp(size_px, style, l, cp));
            }
            let g = self.glyph(size_px, style, cp);
            adv_fp += i32::from(g.advance_fp);
            prev = Some(cp);
        }
        adv_fp
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_line(
        &mut self,
        canvas: &mut PreviewCanvas<'_>,
        size_px: u8,
        style: u8,
        text: &str,
        start_x: i32,
        baseline_y: i32,
        max_x: i32,
    ) -> i32 {
        let mut x_fp = start_x * 16;
        let mut prev: Option<u16> = None;
        for ch in text.chars() {
            let cp = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
            if let Some(l) = prev {
                x_fp += i32::from(self.kern_fp(size_px, style, l, cp));
            }
            let g = self.glyph(size_px, style, cp).clone();
            let pen_x = (x_fp + 8) >> 4;
            if pen_x + i32::from(g.width) > max_x {
                break;
            }
            canvas.blit_glyph(&g, pen_x, baseline_y);
            x_fp += i32::from(g.advance_fp);
            prev = Some(cp);
        }
        (x_fp + 8) >> 4
    }

    fn draw_centered_line(
        &mut self,
        canvas: &mut PreviewCanvas<'_>,
        size_px: u8,
        style: u8,
        text: &str,
        center_x: i32,
        baseline_y: i32,
    ) {
        let width_px = (self.measure_word_fp(size_px, style, text) + 8) >> 4;
        let start_x = (center_x - width_px / 2).max(16);
        self.draw_line(
            canvas,
            size_px,
            style,
            text,
            start_x,
            baseline_y,
            canvas.width as i32 - 16,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_wrapped_runs(
        &mut self,
        canvas: &mut PreviewCanvas<'_>,
        size_px: u8,
        runs: &[(u8, &str)],
        margin_x: i32,
        max_x: i32,
        first_indent: i32,
        mut y: i32,
        line_height: i32,
        max_y: i32,
    ) -> i32 {
        let mut x_fp = (margin_x + first_indent) * 16;
        let max_x_fp = max_x * 16;
        let mut at_line_start = true;

        for &(style, text) in runs {
            // Split into whitespace and word tokens so spaces flow naturally across style changes.
            let mut rest = text;
            while !rest.is_empty() {
                if let Some(ch) = rest.chars().next() {
                    if ch.is_whitespace() {
                        let len = ch.len_utf8();
                        rest = &rest[len..];
                        if !at_line_start {
                            let sp = self.glyph(size_px, style, b' ' as u16).advance_fp;
                            x_fp += i32::from(sp);
                        }
                        continue;
                    }
                }
                let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let word = &rest[..word_end];
                rest = &rest[word_end..];

                let word_w_fp = self.measure_word_fp(size_px, style, word);
                if !at_line_start && x_fp + word_w_fp > max_x_fp {
                    y += line_height;
                    if y > max_y {
                        return y;
                    }
                    x_fp = margin_x * 16;
                }
                let mut prev: Option<u16> = None;
                for ch in word.chars() {
                    let cp = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
                    if let Some(l) = prev {
                        x_fp += i32::from(self.kern_fp(size_px, style, l, cp));
                    }
                    let g = self.glyph(size_px, style, cp).clone();
                    let pen_x = (x_fp + 8) >> 4;
                    if pen_x < max_x {
                        canvas.blit_glyph(&g, pen_x, y);
                    }
                    x_fp += i32::from(g.advance_fp);
                    prev = Some(cp);
                }
                at_line_start = false;
            }
        }
        y + line_height
    }
}
